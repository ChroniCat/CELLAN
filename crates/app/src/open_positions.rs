//! 每个工作簿上次打开位置的本机持久化与恢复。
//!
//! 保存在 `%LOCALAPPDATA%\CELLAN\workbook-positions.json`（按归一化路径做有界 LRU 记录，
//! 最多保留 256 个工作簿，每个工作簿最多额外保留 32 张非当前表的视图位置）。
//!
//! - 打开时由后台打开线程预热缓存，UI 线程 `OpenMsg::Loaded` O(1) 读取，零首帧磁盘 I/O；
//! - 恢复优先级：本机上次打开位置（按表名匹配可见表）> 文件自带 `activeTab` / `WINDOW1` /
//!   `BrtBookView` 与每表 `topLeftCell` / `activeCell` > 首张可见表 `A1`；
//! - 写入时机仅限于文档生命周期边界（关标签、保存/另存完成、重载、重命名、重启、替换打开、
//!   关窗/退出），且未变化时跳过磁盘写，零日常帧与切页开销。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use eframe::egui::Vec2;
use sheetcore::model::{Sheet, Workbook};
use sheetcore::sync::{MAX_COLS, MAX_ROWS};

use crate::debug_flags;
use crate::doc_session::{SheetViewState, TabSlot, opening_zoom};

pub(crate) const MAX_WORKBOOK_POSITIONS: usize = 256;
pub(crate) const MAX_SHEET_POSITIONS_PER_BOOK: usize = 32;
const STORE_FILE_NAME: &str = "workbook-positions.json";
const STORE_VERSION: u32 = 1;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct SavedSheetPosition {
    pub sheet_name: String,
    pub sel: (u32, u32),
    pub scroll_x: f32,
    pub scroll_y: f32,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct WorkbookPosition {
    pub path_key: String,
    pub active_sheet_name: String,
    pub sel: (u32, u32),
    pub scroll_x: f32,
    pub scroll_y: f32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sheet_positions: Vec<SavedSheetPosition>,
    pub updated_at: u64,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct PositionStoreFile {
    version: u32,
    entries: Vec<WorkbookPosition>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    mtime_nanos: u128,
}

#[derive(Default)]
struct PositionCache {
    app_dir: Option<PathBuf>,
    stamp: Option<FileStamp>,
    entries: HashMap<String, WorkbookPosition>,
}

static CACHE: LazyLock<Mutex<PositionCache>> = LazyLock::new(|| Mutex::new(PositionCache::default()));

#[inline]
fn clamp_cell(pos: (u32, u32)) -> (u32, u32) {
    (
        pos.0.min(MAX_ROWS.saturating_sub(1)),
        pos.1.min(MAX_COLS.saturating_sub(1)),
    )
}

#[inline]
fn sanitize_scroll(v: f32) -> f32 {
    if v.is_finite() && v >= 0.0 { v } else { 0.0 }
}

#[inline]
fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn store_path_in(app_dir: &Path) -> PathBuf {
    app_dir.join(STORE_FILE_NAME)
}

fn current_app_dir() -> Option<PathBuf> {
    crate::update::app_dir_opt()
}

fn read_file_stamp(path: &Path) -> Option<FileStamp> {
    let md = std::fs::metadata(path).ok()?;
    let mtime_nanos = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Some(FileStamp {
        len: md.len(),
        mtime_nanos,
    })
}

fn parse_store_bytes(text: &str) -> HashMap<String, WorkbookPosition> {
    let Ok(parsed) = serde_json::from_str::<PositionStoreFile>(text) else {
        return HashMap::new();
    };
    if parsed.version != STORE_VERSION {
        return HashMap::new();
    }
    let mut map = HashMap::with_capacity(parsed.entries.len().min(MAX_WORKBOOK_POSITIONS));
    for mut entry in parsed.entries {
        if entry.path_key.is_empty() || entry.active_sheet_name.is_empty() {
            continue;
        }
        entry.sel = clamp_cell(entry.sel);
        entry.scroll_x = sanitize_scroll(entry.scroll_x);
        entry.scroll_y = sanitize_scroll(entry.scroll_y);
        entry.sheet_positions.truncate(MAX_SHEET_POSITIONS_PER_BOOK);
        for sh in &mut entry.sheet_positions {
            sh.sel = clamp_cell(sh.sel);
            sh.scroll_x = sanitize_scroll(sh.scroll_x);
            sh.scroll_y = sanitize_scroll(sh.scroll_y);
        }
        entry.sheet_positions.retain(|s| !s.sheet_name.is_empty());
        map.insert(entry.path_key.clone(), entry);
    }
    map
}

fn load_from_disk_into(cache: &mut PositionCache, app_dir: &Path) {
    let file = store_path_in(app_dir);
    let stamp = read_file_stamp(&file);
    if cache.app_dir.as_deref() == Some(app_dir) && cache.stamp == stamp {
        return;
    }
    cache.app_dir = Some(app_dir.to_path_buf());
    cache.stamp = stamp;
    cache.entries = match stamp {
        Some(_) => std::fs::read_to_string(&file)
            .ok()
            .map(|text| parse_store_bytes(&text))
            .unwrap_or_default(),
        None => HashMap::new(),
    };
}

fn replace_file_atomic(path: &Path, body: &[u8]) -> std::io::Result<()> {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp-{}-{seq}", std::process::id()));
    let res = std::fs::write(&tmp, body).and_then(|()| {
        if let Err(err) = std::fs::rename(&tmp, path) {
            let replaced = {
                #[cfg(windows)]
                {
                    use std::os::windows::ffi::OsStrExt;
                    use windows_sys::Win32::Storage::FileSystem::{
                        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
                    };
                    let src_w: Vec<u16> = tmp
                        .as_os_str()
                        .encode_wide()
                        .chain(std::iter::once(0))
                        .collect();
                    let dst_w: Vec<u16> = path
                        .as_os_str()
                        .encode_wide()
                        .chain(std::iter::once(0))
                        .collect();
                    unsafe {
                        MoveFileExW(
                            src_w.as_ptr(),
                            dst_w.as_ptr(),
                            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                        ) != 0
                    }
                }
                #[cfg(not(windows))]
                {
                    false
                }
            };
            if !replaced {
                return Err(err);
            }
        }
        Ok(())
    });
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

fn flush_cache_to_disk(cache: &mut PositionCache, app_dir: &Path) {
    let mut entries: Vec<WorkbookPosition> = cache.entries.values().cloned().collect();
    if entries.len() > MAX_WORKBOOK_POSITIONS {
        entries.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| a.path_key.cmp(&b.path_key))
        });
        entries.truncate(MAX_WORKBOOK_POSITIONS);
        cache.entries = entries
            .iter()
            .map(|e| (e.path_key.clone(), e.clone()))
            .collect();
    } else {
        entries.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| a.path_key.cmp(&b.path_key))
        });
    }
    let payload = PositionStoreFile {
        version: STORE_VERSION,
        entries,
    };
    let Ok(bytes) = serde_json::to_vec(&payload) else {
        return;
    };
    let file = store_path_in(app_dir);
    if let Some(parent) = file.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if replace_file_atomic(&file, &bytes).is_err() {
        let _ = std::fs::write(&file, &bytes);
    }
    cache.app_dir = Some(app_dir.to_path_buf());
    cache.stamp = read_file_stamp(&file);
}

#[inline]
fn same_scroll(a: f32, b: f32) -> bool {
    (a - b).abs() < 0.5
}

fn same_position_content(a: &WorkbookPosition, b: &WorkbookPosition) -> bool {
    a.path_key == b.path_key
        && a.active_sheet_name == b.active_sheet_name
        && a.sel == b.sel
        && same_scroll(a.scroll_x, b.scroll_x)
        && same_scroll(a.scroll_y, b.scroll_y)
        && a.sheet_positions.len() == b.sheet_positions.len()
        && a.sheet_positions.iter().zip(&b.sheet_positions).all(|(x, y)| {
            x.sheet_name == y.sheet_name
                && x.sel == y.sel
                && same_scroll(x.scroll_x, y.scroll_x)
                && same_scroll(x.scroll_y, y.scroll_y)
        })
}

/// 生成纯词法归一化路径键（不触碰磁盘或离线网络盘）。
pub(crate) fn position_key(path: &Path) -> Option<String> {
    if path.as_os_str().is_empty() {
        return None;
    }
    let resolved = if path.is_absolute() {
        std::borrow::Cow::Borrowed(path)
    } else if let Ok(cwd) = std::env::current_dir() {
        std::borrow::Cow::Owned(cwd.join(path))
    } else {
        std::borrow::Cow::Borrowed(path)
    };
    let key = crate::recent::normalize_path_for_compare(&resolved);
    (!key.is_empty()).then_some(key)
}

/// 在后台打开线程预热或同步本机位置缓存，避免 UI 线程在首帧触碰磁盘。
pub(crate) fn warm_cache() {
    let Some(app_dir) = current_app_dir() else {
        return;
    };
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    load_from_disk_into(&mut cache, &app_dir);
}

/// 从内存缓存查询指定路径的上次打开位置（若尚未为当前配置目录预热则按需载入一次）。
pub(crate) fn lookup(path: &Path) -> Option<WorkbookPosition> {
    let key = position_key(path)?;
    let app_dir = current_app_dir()?;
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if cache.app_dir.as_deref() != Some(app_dir.as_path()) {
        load_from_disk_into(&mut cache, &app_dir);
    }
    cache.entries.get(&key).cloned()
}

/// 从单个文档状态抓取可持久化的打开位置；加载中或未落盘文档返回 `None`。
pub(crate) fn capture_from_doc(
    wb: &Workbook,
    sheet_idx: usize,
    sel: (u32, u32),
    scroll: Vec2,
    sheet_views: &HashMap<u64, SheetViewState>,
    loading: bool,
) -> Option<WorkbookPosition> {
    if loading {
        return None;
    }
    let path = wb.path.as_deref()?;
    let path_key = position_key(path)?;
    let active_sh = wb.sheets.get(sheet_idx)?;
    if active_sh.hidden {
        return None;
    }
    let active_id = active_sh.identity;
    let mut sheet_positions = Vec::new();
    for sh in &wb.sheets {
        if sh.hidden || sh.identity == active_id {
            continue;
        }
        let Some(view) = sheet_views.get(&sh.identity) else {
            continue;
        };
        let s_sel = clamp_cell(view.sel);
        let sx = sanitize_scroll(view.scroll.x);
        let sy = sanitize_scroll(view.scroll.y);
        if s_sel == (0, 0) && sx < 0.5 && sy < 0.5 {
            continue;
        }
        sheet_positions.push(SavedSheetPosition {
            sheet_name: sh.name.clone(),
            sel: s_sel,
            scroll_x: sx,
            scroll_y: sy,
        });
        if sheet_positions.len() >= MAX_SHEET_POSITIONS_PER_BOOK {
            break;
        }
    }
    Some(WorkbookPosition {
        path_key,
        active_sheet_name: active_sh.name.clone(),
        sel: clamp_cell(sel),
        scroll_x: sanitize_scroll(scroll.x),
        scroll_y: sanitize_scroll(scroll.y),
        sheet_positions,
        updated_at: now_unix_secs(),
    })
}

/// 批量原子写回工作簿位置记录；所有条目与当前缓存内容一致时跳过磁盘写。
pub(crate) fn save_positions(batch: &[WorkbookPosition]) {
    if batch.is_empty() {
        return;
    }
    let Some(app_dir) = current_app_dir() else {
        return;
    };
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    load_from_disk_into(&mut cache, &app_dir);
    let mut changed = false;
    for pos in batch {
        if pos.path_key.is_empty() || pos.active_sheet_name.is_empty() {
            continue;
        }
        let same = cache
            .entries
            .get(&pos.path_key)
            .is_some_and(|old| same_position_content(old, pos));
        if !same {
            cache.entries.insert(pos.path_key.clone(), pos.clone());
            changed = true;
        }
    }
    if changed {
        flush_cache_to_disk(&mut cache, &app_dir);
    }
}

pub(crate) fn save_position(pos: WorkbookPosition) {
    save_positions(&[pos]);
}

/// 批量抓取并持久化工作区内全部已打开标签（含活动与挂起标签）的上次打开位置。
#[allow(clippy::too_many_arguments)]
pub(crate) fn save_workspace_tabs(
    has_open_workbook: bool,
    tabs: &[TabSlot],
    active_wb: &Workbook,
    active_sheet_idx: usize,
    active_sel: (u32, u32),
    active_scroll: Vec2,
    active_sheet_views: &HashMap<u64, SheetViewState>,
    active_loading: bool,
) {
    if !has_open_workbook {
        return;
    }
    let mut batch = Vec::new();
    for tab in tabs {
        let captured = match tab {
            TabSlot::Active => capture_from_doc(
                active_wb,
                active_sheet_idx,
                active_sel,
                active_scroll,
                active_sheet_views,
                active_loading,
            ),
            TabSlot::Parked(doc) => capture_from_doc(
                &doc.core.wb,
                doc.core.sheet_idx,
                doc.core.sel,
                doc.state.view.scroll,
                &doc.state.view.sheet_views,
                doc.core.tasks.open_rx.is_some() || doc.core.tasks.open_path.is_some(),
            ),
        };
        if let Some(pos) = captured {
            batch.push(pos);
        }
    }
    save_positions(&batch);
}

/// 文件原地重命名后迁移对应的上次打开位置记录。
pub(crate) fn rename_path(old_path: &Path, new_path: &Path) {
    let (Some(old_key), Some(new_key)) = (position_key(old_path), position_key(new_path)) else {
        return;
    };
    if old_key == new_key {
        return;
    }
    let Some(app_dir) = current_app_dir() else {
        return;
    };
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    load_from_disk_into(&mut cache, &app_dir);
    if let Some(mut entry) = cache.entries.remove(&old_key) {
        entry.path_key = new_key.clone();
        entry.updated_at = now_unix_secs();
        cache.entries.insert(new_key, entry);
        flush_cache_to_disk(&mut cache, &app_dir);
    }
}

/// 将文件记录的 `topLeftCell` `(row, col)` 换算为网格滚动像素偏移（考虑冻结行列、隐藏行列与缩放/密度）。
pub(crate) fn scroll_for_top_left(
    sh: &Sheet,
    top_left: (u32, u32),
    zoom: f32,
    grid_density: u8,
) -> Vec2 {
    if top_left == (0, 0) {
        return Vec2::ZERO;
    }
    let (fy, fx) = sh.freeze.unwrap_or((0, 0));
    let z = zoom.clamp(0.1, 4.0);
    let row_z = z * crate::grid::density_row_scale(grid_density);
    let sx = if top_left.1 <= fx {
        0.0
    } else {
        let mut cols = sh.cols.clone();
        cols.hide_hidden(&sh.hidden_cols);
        let scaled = if (z - 1.0).abs() < 1e-6 {
            cols
        } else {
            cols.scaled(z)
        };
        sanitize_scroll(scaled.pos(top_left.1) - scaled.pos(fx))
    };
    let sy = if top_left.0 <= fy {
        0.0
    } else {
        let mut rows = sh.rows.clone();
        rows.hide_hidden(&sh.hidden_rows);
        rows.hide_hidden(&sh.hidden_rows_user);
        let scaled = if (row_z - 1.0).abs() < 1e-6 {
            rows
        } else {
            rows.scaled(row_z)
        };
        sanitize_scroll(scaled.pos(top_left.0) - scaled.pos(fy))
    };
    Vec2::new(sx, sy)
}

fn find_visible_sheet_by_name(wb: &Workbook, name: &str) -> Option<usize> {
    wb.sheets
        .iter()
        .position(|s| !s.hidden && s.name == name)
        .or_else(|| {
            wb.sheets
                .iter()
                .position(|s| !s.hidden && sheetcore::path_norm::eq_nfc_case_insensitive(&s.name, name))
        })
}

pub(crate) struct ResolvedOpenView {
    pub sheet_idx: usize,
    pub sel: (u32, u32),
    pub scroll: Vec2,
    pub zoom: f32,
    pub show_gridlines: bool,
    pub show_headings: bool,
    pub reveal_sel: bool,
    pub sheet_views: HashMap<u64, SheetViewState>,
}

/// 结合本机记忆位置与文件内保存视图，解析工作簿打开首帧的活动表、选区、滚动与各表初始视图。
pub(crate) fn resolve_open_view(
    wb: &Workbook,
    grid_density: u8,
    local: Option<&WorkbookPosition>,
) -> ResolvedOpenView {
    let mut sheet_views: HashMap<u64, SheetViewState> = HashMap::new();

    // 1. 先按文件内记录的每表初始位置填充非默认视图（切表时自动还原）
    for sh in &wb.sheets {
        if sh.hidden {
            continue;
        }
        let sel = sh.open_active_cell.map(clamp_cell).unwrap_or((0, 0));
        let zoom = opening_zoom(sh.zoom_scale);
        let scroll = sh
            .open_top_left
            .map(|tl| scroll_for_top_left(sh, clamp_cell(tl), zoom, grid_density))
            .unwrap_or(Vec2::ZERO);
        if sel != (0, 0) || scroll.x >= 0.5 || scroll.y >= 0.5 {
            sheet_views.insert(
                sh.identity,
                SheetViewState {
                    sel,
                    sel_end: sel,
                    scroll,
                    zoom,
                    ..Default::default()
                },
            );
        }
    }

    // 2. 再用本机记录的每表视图覆盖（若有）
    if let Some(loc) = local {
        for saved in &loc.sheet_positions {
            if let Some(idx) = find_visible_sheet_by_name(wb, &saved.sheet_name) {
                let sh = &wb.sheets[idx];
                let sel = clamp_cell(saved.sel);
                sheet_views.insert(
                    sh.identity,
                    SheetViewState {
                        sel,
                        sel_end: sel,
                        scroll: Vec2::new(
                            sanitize_scroll(saved.scroll_x),
                            sanitize_scroll(saved.scroll_y),
                        ),
                        zoom: opening_zoom(sh.zoom_scale),
                        ..Default::default()
                    },
                );
            }
        }
    }

    // 3. 解析活动工作表：优先本机记忆的可见表名，其次文件内 activeTab / WINDOW1 / BrtBookView，最终首张可见表
    let local_active = local.and_then(|loc| {
        find_visible_sheet_by_name(wb, &loc.active_sheet_name).map(|idx| (idx, loc))
    });
    let (sheet_idx, sel, scroll, reveal_sel) = if let Some((idx, loc)) = local_active {
        let sel = clamp_cell(loc.sel);
        let scroll = Vec2::new(sanitize_scroll(loc.scroll_x), sanitize_scroll(loc.scroll_y));
        (idx, sel, scroll, false)
    } else {
        let idx = wb.effective_active_sheet();
        let sh = wb.sheet(idx);
        let zoom = opening_zoom(sh.zoom_scale);
        let sel = sh.open_active_cell.map(clamp_cell).unwrap_or((0, 0));
        if let Some(tl) = sh.open_top_left {
            let scroll = scroll_for_top_left(sh, clamp_cell(tl), zoom, grid_density);
            (idx, sel, scroll, false)
        } else {
            (idx, sel, Vec2::ZERO, sel != (0, 0))
        }
    };

    let active_sh = wb.sheet(sheet_idx);
    let zoom = opening_zoom(active_sh.zoom_scale);
    let view_off = debug_flags::is_set("SC_VIEW_OFF");
    let show_gridlines = !view_off && active_sh.show_gridlines;
    let show_headings = !view_off && active_sh.show_headings;

    // 同步当前表的入口到 sheet_views（保持与本机恢复一致）
    if sel != (0, 0) || scroll.x >= 0.5 || scroll.y >= 0.5 {
        sheet_views.insert(
            active_sh.identity,
            SheetViewState {
                sel,
                sel_end: sel,
                scroll,
                zoom,
                ..Default::default()
            },
        );
    }

    ResolvedOpenView {
        sheet_idx,
        sel,
        scroll,
        zoom,
        show_gridlines,
        show_headings,
        reveal_sel,
        sheet_views,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SheetApp;
    use crate::test_env::TestEnv;
    use eframe::egui;
    use sheetcore::model::{Cell, Value, Workbook};
    use std::time::{Duration, Instant};

    fn make_ledger_xlsx(path: &Path, active_sheet: Option<usize>) {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "2025年".into();
        wb.sheets[0].set(0, 0, Cell { value: Value::Text("旧年".into()), formula: None });
        wb.sheets.push(Sheet::new("2026年"));
        wb.sheets[1].set(0, 0, Cell { value: Value::Text("新年".into()), formula: None });
        wb.sheets[1].set(120, 4, Cell { value: Value::Number(888.0), formula: None });
        wb.sheets.push(Sheet::new("Sheet1"));
        wb.sheets[2].set(0, 0, Cell { value: Value::Text("默认表".into()), formula: None });
        wb.active_sheet = active_sheet;
        sheetcore::xlsx::save_atomic(path, &wb).unwrap();
    }

    fn wait_for_open(app: &mut SheetApp) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while (app.tasks.open_rx.is_some()
            || app.workspace.tabs.iter().any(|t| {
                matches!(t, TabSlot::Parked(doc) if doc.core.tasks.open_rx.is_some())
            }))
            && Instant::now() < deadline
        {
            app.poll_open();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(app.tasks.open_rx.is_none(), "active open did not finish");
        assert!(
            !app.workspace.tabs.iter().any(|t| {
                matches!(t, TabSlot::Parked(doc) if doc.core.tasks.open_rx.is_some())
            }),
            "parked open did not finish"
        );
    }

    fn wait_for_save(app: &mut SheetApp) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.has_pending_save() && Instant::now() < deadline {
            app.poll_save();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!app.has_pending_save(), "save worker did not finish");
    }

    #[test]
    fn store_persistence_lru_cap_rename_and_corrupt_recovery() {
        let env = TestEnv::new("open-pos-store");
        let a = env.path("sub/ledger.xlsx");
        let b = env.path("sub/ledger_renamed.xlsx");

        // Corrupt JSON file on disk degrades gracefully to empty store.
        let store_file = store_path_in(&current_app_dir().unwrap());
        std::fs::create_dir_all(store_file.parent().unwrap()).unwrap();
        std::fs::write(&store_file, b"{corrupt json").unwrap();
        warm_cache();
        assert!(lookup(&a).is_none());

        // Save, lookup, and skip redundant write when content unchanged.
        let key_a = position_key(&a).unwrap();
        let pos = WorkbookPosition {
            path_key: key_a.clone(),
            active_sheet_name: "2026年".into(),
            sel: (120, 4),
            scroll_x: 32.0,
            scroll_y: 2400.0,
            sheet_positions: vec![SavedSheetPosition {
                sheet_name: "Sheet1".into(),
                sel: (10, 2),
                scroll_x: 0.0,
                scroll_y: 180.0,
            }],
            updated_at: 1_000,
        };
        save_position(pos.clone());
        let stamp1 = read_file_stamp(&store_file).unwrap();
        // Equivalent path spellings (forward/back slash & dot segments) resolve to the same entry.
        let alt_a = env.path("sub/./ledger.xlsx");
        let got = lookup(&alt_a).expect("lookup normalized path");
        assert_eq!(got.active_sheet_name, "2026年");
        assert_eq!(got.sel, (120, 4));
        assert_eq!(got.sheet_positions.len(), 1);

        // Identical content (even with newer timestamp) skips disk write.
        let mut same = pos.clone();
        same.updated_at = 9_999;
        save_position(same);
        assert_eq!(read_file_stamp(&store_file).unwrap(), stamp1);

        // Rename migrates entry cleanly.
        rename_path(&a, &b);
        assert!(lookup(&a).is_none());
        assert_eq!(lookup(&b).unwrap().active_sheet_name, "2026年");

        // Bounded LRU eviction at MAX_WORKBOOK_POSITIONS (256).
        let mut many = Vec::new();
        for i in 0..(MAX_WORKBOOK_POSITIONS + 20) {
            let p = env.path(&format!("book_{i:04}.xlsx"));
            many.push(WorkbookPosition {
                path_key: position_key(&p).unwrap(),
                active_sheet_name: "Sheet1".into(),
                sel: (i as u32, 0),
                scroll_x: 0.0,
                scroll_y: 0.0,
                sheet_positions: Vec::new(),
                updated_at: 2_000 + i as u64,
            });
        }
        save_positions(&many);
        let raw = std::fs::read_to_string(&store_file).unwrap();
        let parsed: PositionStoreFile = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed.entries.len(), MAX_WORKBOOK_POSITIONS);
        assert!(lookup(&env.path("book_0000.xlsx")).is_none(), "oldest entry should be evicted");
        assert!(
            lookup(&env.path(&format!("book_{:04}.xlsx", MAX_WORKBOOK_POSITIONS + 19))).is_some(),
            "newest entry should be retained"
        );
    }

    #[test]
    fn resolve_open_view_priority_fallback_and_frozen_scroll_math() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "2025年".into();
        wb.sheets.push(Sheet::new("2026年"));
        let s1 = 1;
        wb.sheets.push(Sheet::new("Sheet1"));
        let s2 = 2;
        wb.active_sheet = Some(s1);
        wb.sheets[s1].freeze = Some((2, 1));
        wb.sheets[s1].open_top_left = Some((10, 3));
        wb.sheets[s1].open_active_cell = Some((12, 4));
        wb.sheets[s2].open_active_cell = Some((30, 5));
        wb.sheets[s2].open_top_left = None;

        // 1) No local memory -> uses file active_sheet + frozen topLeftCell scroll.
        let r_file = resolve_open_view(&wb, 0, None);
        assert_eq!(r_file.sheet_idx, s1);
        assert_eq!(r_file.sel, (12, 4));
        assert!(!r_file.reveal_sel);
        let expected_scroll = scroll_for_top_left(&wb.sheets[s1], (10, 3), 1.0, 0);
        assert!(expected_scroll.x > 0.0 && expected_scroll.y > 0.0);
        assert_eq!(r_file.scroll, expected_scroll);
        // Non-active sheet with open_active_cell is also pre-seeded in sheet_views.
        assert_eq!(r_file.sheet_views.get(&wb.sheets[s2].identity).map(|v| v.sel), Some((30, 5)));

        // 2) Local position overrides file active_sheet.
        let local = WorkbookPosition {
            path_key: "dummy".into(),
            active_sheet_name: "Sheet1".into(),
            sel: (44, 6),
            scroll_x: 15.0,
            scroll_y: 900.0,
            sheet_positions: vec![SavedSheetPosition {
                sheet_name: "2025年".into(),
                sel: (3, 1),
                scroll_x: 0.0,
                scroll_y: 60.0,
            }],
            updated_at: 1,
        };
        let r_local = resolve_open_view(&wb, 0, Some(&local));
        assert_eq!(r_local.sheet_idx, s2);
        assert_eq!(r_local.sel, (44, 6));
        assert_eq!(r_local.scroll, Vec2::new(15.0, 900.0));
        assert_eq!(r_local.sheet_views.get(&wb.sheets[0].identity).map(|v| v.sel), Some((3, 1)));

        // 3) Remembered sheet hidden/deleted -> falls back cleanly to file active_sheet.
        wb.sheets[s2].hidden = true;
        let r_fallback = resolve_open_view(&wb, 0, Some(&local));
        assert_eq!(r_fallback.sheet_idx, s1);
        assert_eq!(r_fallback.sel, (12, 4));

        // 4) File active sheet has activeCell != A1 without topLeftCell -> requests reveal_sel.
        wb.sheets[s2].hidden = false;
        wb.active_sheet = Some(s2);
        let r_reveal = resolve_open_view(&wb, 0, None);
        assert_eq!(r_reveal.sheet_idx, s2);
        assert_eq!(r_reveal.sel, (30, 5));
        assert_eq!(r_reveal.scroll, Vec2::ZERO);
        assert!(r_reveal.reveal_sel);

        // 5) capture_from_doc skips while loading or when path is None.
        assert!(capture_from_doc(&wb, s1, (5, 5), Vec2::ZERO, &HashMap::new(), false).is_none());
        wb.path = Some(PathBuf::from("C:/tmp/test.xlsx"));
        assert!(capture_from_doc(&wb, s1, (5, 5), Vec2::ZERO, &HashMap::new(), true).is_none());
        assert!(capture_from_doc(&wb, s1, (5, 5), Vec2::ZERO, &HashMap::new(), false).is_some());
    }

    #[test]
    fn e2e_reopen_restores_last_sheet_cell_scroll_without_saving_and_syncs_active_tab_on_save() {
        let env = TestEnv::new("open-pos-e2e");
        let ledger = env.path("hsbc_ledger.xlsx");
        make_ledger_xlsx(&ledger, None);

        // Session 1: open file (defaults to 2025年), visit Sheet1, then switch to 2026年 at (120, 4)
        // with non-zero scroll, and close tab WITHOUT saving (wb.dirty stays false).
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.open_path(ledger.clone());
        wait_for_open(&mut app);
        assert_eq!(app.sheet_idx, 0);
        assert_eq!(app.wb.sheet(app.sheet_idx).name, "2025年");

        assert!(crate::structural_ops::switch_sheet_view(&mut *app, 2));
        app.sel = (8, 2);
        app.sel_end = (8, 2);
        app.doc.view.scroll = Vec2::new(0.0, 160.0);

        assert!(crate::structural_ops::switch_sheet_view(&mut *app, 1));
        app.sel = (120, 4);
        app.sel_end = (120, 4);
        app.doc.view.scroll = Vec2::new(40.0, 2400.0);
        assert!(!app.wb.dirty, "switching sheets and scrolling must not dirty workbook");

        app.force_close_tab(app.workspace.active_tab);

        // Session 2: reopen the same file -> lands directly on 2026年, (120, 4), scroll (40, 2400).
        app.open_path(ledger.clone());
        wait_for_open(&mut app);
        assert_eq!(app.sheet_idx, 1, "reopen must restore last active sheet 2026年");
        assert_eq!(app.sel, (120, 4));
        assert_eq!(app.sel_end, (120, 4));
        assert_eq!(app.doc.view.scroll, Vec2::new(40.0, 2400.0));
        // Switching to previously visited Sheet1 also restores its saved view!
        assert!(crate::structural_ops::switch_sheet_view(&mut *app, 2));
        assert_eq!(app.sel, (8, 2));
        assert_eq!(app.doc.view.scroll, Vec2::new(0.0, 160.0));

        // Edit a cell on Sheet1 and save in-place -> file itself now records activeTab="2".
        app.begin_edit(Some("已核对".into()));
        assert!(app.commit_edit(None));
        app.save(false);
        wait_for_save(&mut app);
        drop(app);

        // Reopen on a fresh local store (simulating another machine / Excel) -> opens on Sheet1 from file's activeTab.
        let reopened_core = sheetcore::xlsx::load(&ledger).unwrap();
        assert_eq!(reopened_core.active_sheet, Some(2));
        let saved_bytes = std::fs::read(&ledger).unwrap();
        drop(env);

        let env_clean = TestEnv::new("open-pos-e2e-clean-pc");
        let ledger_copy = env_clean.path("hsbc_ledger_from_colleague.xlsx");
        std::fs::write(&ledger_copy, &saved_bytes).unwrap();
        let mut app2 = SheetApp::new_with_context(&ctx, None);
        app2.open_path(ledger_copy);
        wait_for_open(&mut app2);
        assert_eq!(app2.sheet_idx, 2, "fresh machine must honor file activeTab");
    }

    #[test]
    fn e2e_window_drop_and_parked_tab_restore_last_open_positions() {
        let env = TestEnv::new("open-pos-drop-parked");
        let book_a = env.path("book_a.xlsx");
        let book_b = env.path("book_b.xlsx");
        make_ledger_xlsx(&book_a, None);
        make_ledger_xlsx(&book_b, None);

        let ctx = egui::Context::default();
        {
            let mut app = SheetApp::new_with_context(&ctx, None);
            app.open_path(book_a.clone());
            wait_for_open(&mut app);
            assert!(crate::structural_ops::switch_sheet_view(&mut *app, 1));
            app.sel = (25, 3);
            app.sel_end = (25, 3);
            app.doc.view.scroll = Vec2::new(0.0, 500.0);

            // Open book_b in a new tab (parks book_a at its position on 2026年).
            crate::doc_io::tabs::open_in_new_tab(&mut *app, book_b.clone());
            wait_for_open(&mut app);
            assert!(crate::structural_ops::switch_sheet_view(&mut *app, 2));
            app.sel = (42, 1);
            app.sel_end = (42, 1);
            app.doc.view.scroll = Vec2::new(12.0, 820.0);
            // Drop SheetApp without explicitly closing tabs (simulates window close / exit).
        }

        // Reopen book_b as active tab and book_a as a parked background tab.
        let mut app2 = SheetApp::new_with_context(&ctx, None);
        app2.open_path(book_b.clone());
        wait_for_open(&mut app2);
        assert_eq!(app2.sheet_idx, 2);
        assert_eq!(app2.sel, (42, 1));
        assert_eq!(app2.doc.view.scroll, Vec2::new(12.0, 820.0));

        // Open book_a in a new tab and immediately switch back to tab 0 while it loads,
        // exercising `poll_parked_open_tabs` directly.
        crate::doc_io::tabs::open_in_new_tab(&mut *app2, book_a.clone());
        crate::doc_io::tabs::switch_tab(&mut *app2, 0);
        wait_for_open(&mut app2);
        // Active tab is still book_b; parked tab 1 (book_a) must already have restored its position.
        assert_eq!(app2.sheet_idx, 2);
        match &app2.workspace.tabs[1] {
            TabSlot::Parked(doc) => {
                assert_eq!(doc.core.sheet_idx, 1, "parked tab must restore active sheet");
                assert_eq!(doc.core.sel, (25, 3), "parked tab must restore selection");
                assert_eq!(doc.state.view.scroll, Vec2::new(0.0, 500.0));
            }
            TabSlot::Active => panic!("expected tab 1 to be parked"),
        }
        // Switching to tab 1 activates book_a with its restored position intact.
        crate::doc_io::tabs::switch_tab(&mut *app2, 1);
        assert_eq!(app2.sheet_idx, 1);
        assert_eq!(app2.sel, (25, 3));
        assert_eq!(app2.doc.view.scroll, Vec2::new(0.0, 500.0));
    }

    #[test]
    fn e2e_sc_sel_probe_overrides_saved_open_position() {
        let env = TestEnv::new("open-pos-sc-sel");
        let ledger = env.path("probe_ledger.xlsx");
        make_ledger_xlsx(&ledger, Some(1));
        let key = position_key(&ledger).unwrap();
        save_position(WorkbookPosition {
            path_key: key,
            active_sheet_name: "2026年".into(),
            sel: (88, 5),
            scroll_x: 20.0,
            scroll_y: 1200.0,
            sheet_positions: Vec::new(),
            updated_at: now_unix_secs(),
        });

        env.sc("SC_SEL", "3,2");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.open_path(ledger);
        wait_for_open(&mut app);
        assert_eq!(app.sel, (3, 2), "SC_SEL must remain respected over remembered selection");
        assert_eq!(app.doc.view.scroll, Vec2::ZERO);
    }
}
