//! 无界面自检与验收探针模块（M2-3a 窄接口抽离）。
//!
//! 将原散落在 `main.rs` 的 `poll_open` 启动后 `SC_*` 验收钩子与全部 `*_probe` 探针函数统一收拢至此：
//! - 通过 [`HeadlessProbeHost`] 与短生命周期 [`ProbeCore`] 解耦宿主；
//! - [`ProbeCore`] 保留原汁原味的 `wb` / `undo` 字段名，确保 M1 存量棘轮 1:1 透明迁移、不以包装函数规避门禁；
//! - 本模块生产代码对顶层应用结构体完全不可见（0 反向耦合）。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use eframe::egui;
use sheetcore::{Cell, Value, Workbook, cell_name};

use crate::app_state::{CanvasFocus, ProbeState};
use crate::clipboard::Clip;
use crate::debug_flags;
use crate::doc_session::DocState;
use crate::spark_edit::SparkDlg;
use crate::ui_prefs;

/// 无界面自检的输出目录：`SC_PROBE_DIR` 显式指定，否则用系统临时目录下的
/// `sheets-native-probe-<pid>`。绝不写固定开发路径——以前的 `F:/Finance/work`
/// 在别的机器上不存在，自检就悄悄什么都不产出。
pub(crate) fn probe_dir() -> Option<PathBuf> {
    let dir = match std::env::var("SC_PROBE_DIR") {
        Ok(p) if !p.trim().is_empty() => PathBuf::from(p),
        _ => std::env::temp_dir().join(format!("sheets-native-probe-{}", std::process::id())),
    };
    if let Err(e) = std::fs::create_dir_all(&dir) {
        eprintln!("[probe] 无法创建输出目录 {}：{e}", dir.display());
        return None;
    }
    Some(dir)
}

/// 打印 p50/p95/max（毫秒），n 为样本数。
pub(crate) fn probe_stats(times: &mut Vec<f64>) -> (usize, f64, f64, f64) {
    times.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = times.len();
    if n == 0 {
        return (0, 0.0, 0.0, 0.0);
    }
    let p50 = times[n / 2];
    let p95 = times[((n as f64 * 0.95) as usize).min(n - 1)];
    let mx = *times.last().unwrap();
    (n, p50, p95, mx)
}

pub(crate) fn is_headless_probe_env() -> bool {
    if !debug_flags::has_any_sc() {
        return false;
    }
    const PROBE_VARS: &[&str] = &[
        "SC_SHOT",
        "SC_DUMP",
        "SC_UI_LOG",
        "SC_RIBBON_ACTION",
        "SC_NO_OPEN_DIALOG",
        "SC_NO_CLOSE_PROMPT",
        "SC_FRAME_EXIT",
        "SC_SAVE_EXIT",
        "SC_RECALC_EXIT",
        "SC_EXPORT_PDF_EXIT",
        "SC_PRINT_EXIT",
        "SC_LOCK",
        "SC_LOCK_TRY",
        "SC_FORCE_FAIL",
    ];
    PROBE_VARS.iter().any(|k| debug_flags::is_set(k))
}

fn parse_addr(s: &str) -> Option<(u32, u32)> {
    crate::parse_a1_ref(s.trim().trim_start_matches('$').replace('$', "").as_str())
}

fn parse_rect(s: &str) -> Option<(u32, u32, u32, u32)> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    if let Some(r) = sheetcore::table::parse_a1(t) {
        return Some(r);
    }
    crate::parse_a1_ref(t).map(|(r, c)| (r, c, r, c))
}

fn parse_u32_pair(s: &str) -> Option<(u32, u32)> {
    let (a, b) = s.split_once(',')?;
    Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
}

/// 解析 `SC_LEVEL` 大纲层级参数：仅接受显式 ASCII `'r'`（行）或 `'c'`（列）前缀后接 `>= 1` 的无符号整数。
pub(crate) fn parse_outline_level_spec(spec: &str) -> Result<(bool, u8), String> {
    let trimmed = spec.trim();
    let (rows, rest) = if let Some(rest) = trimmed.strip_prefix('r') {
        (true, rest)
    } else if let Some(rest) = trimmed.strip_prefix('c') {
        (false, rest)
    } else {
        return Err(format!(
            "SC_LEVEL 参数无效（{spec:?}）：须以 ASCII 'r' 或 'c' 开头后接层级数字"
        ));
    };
    let level = rest
        .trim()
        .parse::<u8>()
        .ok()
        .filter(|&k| k >= 1)
        .ok_or_else(|| format!("SC_LEVEL 层级无效（{spec:?}）：须为 >= 1 的整数层级"))?;
    Ok((rows, level))
}

/// 探针执行期借用的核心单文档投影视图。
/// 保留 `wb` 与 `undo` 原始字段名，使既有裸写棘轮完整可观测。
pub(crate) struct ProbeCore<'a> {
    pub(crate) wb: &'a mut Workbook,
    pub(crate) undo: &'a mut sheetcore::undo::UndoStack,
    pub(crate) sheet_idx: &'a mut usize,
    pub(crate) sel: &'a mut (u32, u32),
    pub(crate) sel_end: &'a mut (u32, u32),
    pub(crate) doc_gen: &'a mut u64,
    pub(crate) status: &'a mut String,
    pub(crate) has_net: bool,
    pub(crate) has_open_rx: bool,
    pub(crate) app_t0: Instant,
}

/// 无界面探针宿主窄接口。
pub(crate) trait HeadlessProbeHost {
    fn core_mut(&mut self) -> ProbeCore<'_>;
    fn doc_mut(&mut self) -> &mut DocState;
    fn probes_mut(&mut self) -> &mut ProbeState;

    /// 若当前尚未选中形状则将焦点切到形状 0 并返回主选中索引。
    fn ensure_textbox_focus(&mut self) -> usize;
    fn canvas_focus(&self) -> &CanvasFocus;
    fn set_canvas_focus(&mut self, focus: CanvasFocus);

    /// 返回 `(pending_tab_switch, active_tab, tab_count)`。
    fn workspace_tabs_mut(&mut self) -> (&mut Option<usize>, usize, usize);
    fn tab_title(&self, idx: usize) -> String;

    fn set_cse_pending(&mut self, pending: bool);
    fn clip_slot_mut(&mut self) -> &mut Option<Clip>;
    fn set_find_replace_terms(&mut self, find: String, replace: String);
    fn invalid_cache_mut(&mut self) -> (&mut u64, &BTreeSet<(u32, u32)>);

    fn set_ribbon_tab(&mut self, tab: usize);
    fn open_ribbon_dropdown(&mut self, id: &str, pos: egui::Pos2) -> bool;
    fn open_ribbon_menu(&mut self, menu_id: &str, pos: egui::Pos2, sub_id: Option<&str>) -> bool;

    // Narrow dialog hooks
    fn clone_spark_dlg(&self) -> Option<SparkDlg>;
    fn clear_spark_dlg(&mut self);
    fn set_unhide_open(&mut self, open: bool);
    fn set_fmt_tab(&mut self, tab: u8);
    fn set_rev_open(&mut self, open: bool);
    fn set_xlink_dlg(&mut self, open: bool);
    fn set_cf_mgr(&mut self, open: bool);
    fn set_chart_mgr(&mut self, open: bool);
    fn set_paste_special(&mut self, open: bool);
    fn set_about_open(&mut self, open: bool);
    fn set_members_open(&mut self, open: bool);
    fn set_a11y_open(&mut self, open: bool);
    fn a11y_issues(&self) -> &[sheetcore::a11y::Issue];
    fn set_symbol_dlg(&mut self, open: bool);
    fn set_ec_options(&mut self, open: bool);
    fn error_list_mut(&mut self) -> &mut Vec<sheetcore::errors::Issue>;
    fn configure_zh_preview(
        &mut self,
        all_sheets: bool,
        sheet: Option<usize>,
        variant: Option<sheetcore::zhconv::Variant>,
    );
    fn open_zh_preview_dlg(&mut self) -> (usize, sheetcore::zhconv::Variant);
    fn set_outline_set_dlg(&mut self, open: bool);
    fn set_proof_only_sel(&mut self, only_sel: bool);
    fn proof_issues(&self) -> &[sheetcore::proof::ProofIssue];
    fn set_scen_dlg(&mut self, open: bool);
    fn scen_msg(&self) -> &str;
    fn set_print_job(&mut self, printer: String, copies: Option<u32>);
    fn macro_modules(&self) -> Option<&[sheetcore::vba_src::VbaModule]>;

    // Action hooks
    fn trace_precedents(&mut self);
    fn trace_dependents(&mut self);
    fn start_filter(&mut self);
    fn selected_filter_range(&self) -> Option<(u32, u32, u32, u32)>;
    fn spark_open_create(&mut self, kind: sheetcore::sparkline::SparkKind);
    fn spark_commit(&mut self, dlg: &SparkDlg) -> Result<usize, String>;
    fn spark_open_edit(&mut self);
    fn tb_create(&mut self, x: f32, y: f32, w: f32, h: f32);
    fn tb_commit(&mut self, idx: usize, draft: sheetcore::textbox::TextBox);
    fn tb_open_edit(&mut self, idx: usize);
    fn insert_picture_file(&mut self, path: &Path);
    fn pic_commit(&mut self, label: &str, before: Vec<sheetcore::pic::Picture>);
    fn view_axes(&self) -> (Arc<sheetcore::layout::Axis>, Arc<sheetcore::layout::Axis>);
    fn hide_current_sheet(&mut self);
    fn view_capture(&self, name: &str) -> ui_prefs::SavedView;
    fn views_key(&self) -> String;
    fn view_apply(&mut self, idx: usize);
    fn forecast_run(&mut self, range: &str, periods: u32) -> Result<String, String>;
    fn subtotal_run(
        &mut self,
        range: &str,
        key: &str,
        value_cols: &str,
        f: sheetcore::subtotal::SubFn,
    ) -> Result<String, String>;
    fn flashfill_run(
        &mut self,
        range: &str,
        src: &str,
        dst: &str,
        aux: &str,
    ) -> Result<String, String>;
    fn consolidate_run(
        &mut self,
        sources: &str,
        f: sheetcore::consolidate::ConsFn,
        row_labels: bool,
        col_labels: bool,
    ) -> Result<String, String>;
    fn open_format_dialog(&mut self);
    fn open_protect_sheet_dialog(&mut self);
    fn find_open_new_session(&mut self);
    fn open_dv_dialog(&mut self);
    fn reload_charts(&mut self);
    fn start_host(&mut self);
    fn a11y_scan(&mut self);
    fn open_error_check(&mut self);
    fn goal_seek_run(
        &mut self,
        tr: u32,
        tc: u32,
        goal: f64,
        vr: u32,
        vc: u32,
    ) -> Result<f64, String>;
    fn toggle_detail(&mut self, hide: bool);
    fn zh_preview_scan(&mut self);
    fn set_outline_level(&mut self, rows: bool, level: u8);
    fn recalc_filter_hidden(&mut self);
    fn open_probe_filter_popup(
        &mut self,
        range: (u32, u32, u32, u32),
        col: u32,
        anchor: egui::Pos2,
        search: String,
        ops_open: bool,
        ops_anchor: egui::Pos2,
    );
    fn open_proof(&mut self);
    fn proof_fix_cells(&mut self, cells: Vec<(u32, u32)>);
    fn proof_apply_fix(&mut self, only_sel: bool);
    fn zh_convert(&mut self, to_trad: bool, variant: sheetcore::zhconv::Variant);
    fn group_selection(&mut self);
    fn finish_sheet_change(&mut self);
    fn show_scenario(&mut self, idx: usize);
    fn build_scenario_summary(&mut self, results: &str) -> Result<String, String>;
    fn data_table_run(
        &mut self,
        row_in: Option<(u32, u32)>,
        col_in: Option<(u32, u32)>,
    ) -> Result<(String, usize), String>;
    fn revert_revision(&mut self, idx: usize);
    fn apply_style_probe(&mut self, f: &dyn Fn(&mut sheetcore::style::CellStyle));
    fn current_style(&self) -> sheetcore::style::CellStyle;
    fn copy_selection_by(&mut self, dr: i64, dc: i64);
    fn shift_insert_by(&mut self, dr: i64, dc: i64);
    fn move_selection_by(&mut self, dr: i64, dc: i64);
    fn print_to_printer(&mut self);
    fn export_pdf_to(&mut self, path: &Path);
    fn release_lock(&mut self);
    fn begin_edit_for_lease_probe(&mut self);
    fn import_csv_from(&mut self, path: &Path);
    fn finish_csv_probe(&mut self);
    fn refresh_import(&mut self);
    fn attach_query_tables(&mut self);
    fn commit_chart(&mut self, ch: sheetcore::charts::Chart);
    fn make_table(&mut self);
    fn begin_edit_with(&mut self, init: Option<String>);
    fn set_editing_buf(&mut self, text: String);
    fn commit_edit(&mut self, advance: Option<(i32, i32)>);
    fn compute_invalid(&mut self);
    fn clip_copy(&mut self, cut: bool, ctx: &egui::Context);
    fn clip_paste(&mut self, values_only: bool, text: Option<String>);
    fn replace_all(&mut self);
    fn add_sheet(&mut self);
    fn move_sheet(&mut self, idx: usize, delta: i32);
    fn delete_sheet(&mut self, idx: usize);
    fn run_probe_sort(&mut self);
    fn run_dedup(&mut self);
    fn run_probe_split(&mut self);
    fn fill_to(&mut self, target_row: u32, vertical: bool);
    fn autofit_col(&mut self, ctx: &egui::Context, col: u32);
    fn open_macro_view(&mut self);
    fn structural(&mut self, op: sheetcore::structural::Structural);
    fn ribbon_action(&mut self, action: &str, ctx: &egui::Context);
    fn clear_selection(&mut self);
    fn do_undo(&mut self, redo: bool);
    fn run_macro_via_excel(&mut self, name: &str);
    fn switch_tab(&mut self, idx: usize);
    fn open_in_new_tab(&mut self, path: PathBuf);
}

/// 打开工作簿后的无界面 `SC_*` 验收钩子（原内联在 `poll_open` 的 `OpenMsg::Loaded` 分支）。
pub(crate) fn run_post_load_probes(host: &mut impl HeadlessProbeHost) {
    // 无界面验收钩子：SC_FONT=字体名 把字体套到当前选区（走真实的 apply_style，
    // 含样式去重、撤销事务、协作广播），SC_SAVE=路径 立刻另存一份
    // 无界面验收：SC_XLINK_REFRESH=1 打开后立刻更新外部链接并重算
    if std::env::var("SC_XLINK_REFRESH").is_ok() {
        let c = host.core_mut();
        if !c.wb.links.is_empty() {
            let rep = sheetcore::xlinks::refresh(c.wb);
            sheetcore::formula::recalc_all(c.wb);
            // 让还在路上的后台重算作废，别拿旧快照盖掉刷新结果
            *c.doc_gen = c.doc_gen.wrapping_add(1);
            eprintln!(
                "[xlink] 更新 {} 个，失败 {:?}，A1={:?}",
                rep.ok,
                rep.failed,
                c.wb.sheets[0].get(0, 0).map(|cell| cell.value.display())
            );
        }
    }

    // 无界面验收：SC_TRACE=prec|dep 打开后直接画追踪箭头；SC_SHOW_FORMULAS=1 显示公式
    match std::env::var("SC_TRACE").as_deref() {
        Ok("prec") => {
            if let Ok(v) = std::env::var("SC_SEL") {
                if let Some((r, c_col)) = parse_u32_pair(&v) {
                    let core = host.core_mut();
                    *core.sel = (r, c_col);
                    *core.sel_end = (r, c_col);
                }
            }
            host.trace_precedents();
            eprintln!("[trace] arrows={}", host.doc_mut().analysis.trace_arrows.len());
        }
        Ok("outline") => {
            let c = host.core_mut();
            let sh = c.wb.sheet(*c.sheet_idx);
            eprintln!(
                "[outline] rows={} cols={} max={:?}",
                sh.row_levels.len(),
                sh.col_levels.len(),
                sh.row_levels.values().copied().max()
            );
        }
        Ok("dep") => {
            host.trace_dependents();
            eprintln!("[trace] arrows={}", host.doc_mut().analysis.trace_arrows.len());
        }
        _ => {}
    }

    if std::env::var("SC_SHOW_FORMULAS").is_ok() {
        host.doc_mut().view.show_formulas = true;
    }

    // 无界面验收：SC_FILTER=1 打开后按当前区域启用筛选
    if std::env::var("SC_FILTER").is_ok() {
        let has_filter = {
            let c = host.core_mut();
            c.wb.sheet(*c.sheet_idx).filters().next().is_some()
        };
        if !has_filter {
            host.start_filter();
            eprintln!("[filter] range={:?}", host.selected_filter_range());
        }
    }

    // 无界面验收：SC_SPARK=line|column|loss 按当前选区建一条迷你图
    if let Ok(k) = std::env::var("SC_SPARK") {
        let kind = match k.as_str() {
            "column" => sheetcore::sparkline::SparkKind::Column,
            "loss" => sheetcore::sparkline::SparkKind::WinLoss,
            _ => sheetcore::sparkline::SparkKind::Line,
        };
        host.spark_open_create(kind);
        let d = host.clone_spark_dlg();
        match d.map(|d| host.spark_commit(&d)) {
            Some(Ok(n)) => {
                let c = host.core_mut();
                let sh = c.wb.sheet(*c.sheet_idx);
                eprintln!(
                    "[spark] 新建 {n} 条，表内共 {} 条，dirty={}",
                    sh.sparklines.len(),
                    sh.sparklines_dirty
                );
            }
            Some(Err(e)) => eprintln!("[spark] 失败：{e}"),
            None => {}
        }
        host.clear_spark_dlg();
    }

    // 无界面验收：SC_TEXTBOX="x,y,w,h" 在表格原点放一个文本框（文字取 SC_TB_TEXT）
    if let Ok(spec) = std::env::var("SC_TEXTBOX") {
        let v: Vec<f32> = spec
            .split(',')
            .filter_map(|x| x.trim().parse::<f32>().ok())
            .collect();
        if v.len() == 4 {
            let (before_len, before_ids): (usize, BTreeSet<u32>) = {
                let c = host.core_mut();
                let tbs = &c.wb.sheet(*c.sheet_idx).textboxes;
                (tbs.len(), tbs.iter().map(|tb| tb.id).collect())
            };
            host.tb_create(v[0], v[1], v[2], v[3]);
            let created_idx = {
                let focus_idx = host.canvas_focus().shape_primary();
                let c = host.core_mut();
                let tbs = &c.wb.sheet(*c.sheet_idx).textboxes;
                if tbs.len() <= before_len {
                    None
                } else if let Some(idx) = focus_idx
                    && tbs.get(idx).is_some_and(|tb| !before_ids.contains(&tb.id))
                {
                    Some(idx)
                } else {
                    tbs.iter()
                        .enumerate()
                        .rev()
                        .find_map(|(i, tb)| (!before_ids.contains(&tb.id)).then_some(i))
                        .or_else(|| (tbs.len() > before_len).then_some(tbs.len() - 1))
                }
            };
            if let Some(idx) = created_idx {
                if let Ok(t) = std::env::var("SC_TB_TEXT") {
                    let tb = {
                        let c = host.core_mut();
                        c.wb.sheet(*c.sheet_idx).textboxes.get(idx).cloned()
                    };
                    if let Some(mut tb) = tb {
                        tb.text = t;
                        host.tb_commit(idx, tb);
                    }
                }
                let c = host.core_mut();
                let sh = c.wb.sheet(*c.sheet_idx);
                if let Some(tb) = sh.textboxes.get(idx) {
                    eprintln!(
                        "[tb] 新建 idx={idx} 共 {} 个，rect={:?}",
                        sh.textboxes.len(),
                        tb.rect_px(
                            &sheetcore::layout::Axis::new(sheetcore::layout::DEFAULT_COL_W),
                            &sheetcore::layout::Axis::new(sheetcore::layout::DEFAULT_ROW_H)
                        )
                    );
                }
            } else {
                let c = host.core_mut();
                let count = c.wb.sheet(*c.sheet_idx).textboxes.len();
                eprintln!("[tb] 插入被拒绝或未生效（共 {count} 个）：{}", c.status);
            }
        }
    }

    if let Ok(v) = std::env::var("SC_PIC_SEL") {
        if let Ok(i) = v.parse::<usize>() {
            host.set_canvas_focus(CanvasFocus::Picture(i));
            eprintln!("[pic] 选中 {i}");
        }
    }

    if let Ok(p) = std::env::var("SC_INSERT_PIC") {
        host.insert_picture_file(Path::new(&p));
        let c = host.core_mut();
        eprintln!("[pic] 插入 {p} -> {:?}", c.status);
    }

    if let Ok(spec) = std::env::var("SC_PIC_RECT") {
        if let Some((idx, rect)) = spec.split_once(':') {
            let v: Vec<u32> = rect
                .split(',')
                .filter_map(|x| x.trim().parse::<u32>().ok())
                .collect();
            let i: usize = idx.trim().parse().unwrap_or(0);
            if v.len() == 4 {
                let before = {
                    let c = host.core_mut();
                    let si = *c.sheet_idx;
                    let before = c.wb.sheet(si).pictures.clone();
                    if let Some(pic) = c.wb.sheet_mut(si).pictures.get_mut(i) {
                        pic.rect = (v[0], v[1], v[2], v[3]);
                    }
                    before
                };
                host.pic_commit("移动图片", before);
                eprintln!("[pic] 改矩形 {spec}");
            }
        }
    }

    if let Ok(v) = std::env::var("SC_TB_SEL") {
        if let Ok(i) = v.parse::<usize>() {
            host.set_canvas_focus(CanvasFocus::shape_single(i));
            eprintln!("[tb] 选中 {i}");
        }
    }

    // 无界面验收：SC_TB_RECT="x,y,w,h" 改选中文本框的位置（走 set_rect_px）
    if let Ok(spec) = std::env::var("SC_TB_RECT") {
        let v: Vec<f32> = spec
            .split(',')
            .filter_map(|x| x.trim().parse::<f32>().ok())
            .collect();
        if v.len() == 4 {
            if let Some(i) = host.canvas_focus().shape_primary() {
                let (cols, rows) = host.view_axes();
                let c = host.core_mut();
                let si = *c.sheet_idx;
                let before = c.wb.sheet(si).textboxes.clone();
                {
                    let sh = c.wb.sheet_mut(si);
                    if let Some(tb) = sh.textboxes.get_mut(i) {
                        tb.set_rect_px(&cols, &rows, v[0], v[1], v[2], v[3]);
                        sh.textboxes_dirty = true;
                    }
                }
                let after = c.wb.sheet(si).textboxes.clone();
                c.wb.dirty = true;
                *c.doc_gen = c.doc_gen.wrapping_add(1);
                c.undo.push(sheetcore::undo::Action {
                    label: "移动文本框".into(),
                    merges: None,
                    deltas: Vec::new(),
                    focus: (si, c.sel.0, c.sel.1),
                    snap_before: None,
                    snap_after: None,
                    by_site: 0,
                    pictures: None,
                    shapes: Some(sheetcore::undo::ShapeEdit {
                        sheet: si,
                        before,
                        after,
                    }),
                    refresh_sizes: None,
                });
                eprintln!("[tb] 改位置 {spec}");
            }
        }
    }

    // 无界面验收：SC_HIDE_SHEET=n 隐藏第 n 张表；SC_UNHIDE=1 打开取消隐藏窗口
    if let Ok(v) = std::env::var("SC_HIDE_SHEET") {
        if let Ok(i) = v.parse::<usize>() {
            let valid = {
                let c = host.core_mut();
                if i < c.wb.sheets.len() {
                    *c.sheet_idx = i;
                    true
                } else {
                    false
                }
            };
            if valid {
                host.hide_current_sheet();
                let c = host.core_mut();
                eprintln!(
                    "[hide] {} 隐藏={:?} 当前={}",
                    i,
                    c.wb.sheets.iter().map(|s| s.hidden).collect::<Vec<_>>(),
                    *c.sheet_idx
                );
            }
        }
    }

    // UI-25 证据：SC_HIDE_ROWS=2,3 / SC_HIDE_COLS=2 写和右键菜单相同的手动隐藏标记
    if let Ok(spec) = std::env::var("SC_HIDE_ROWS") {
        let rows: Vec<u32> = spec
            .split(',')
            .filter_map(|x| x.trim().parse::<u32>().ok())
            .filter(|r| *r > 0)
            .map(|r| r - 1)
            .collect();
        let c = host.core_mut();
        let sh = c.wb.sheet_mut(*c.sheet_idx);
        for r in &rows {
            sh.hidden_rows_user.insert(*r);
        }
        sh.layout_dirty = true;
        *c.doc_gen = c.doc_gen.wrapping_add(1);
        eprintln!(
            "[ui25] 隐藏行（1 基）{:?}",
            rows.iter().map(|r| r + 1).collect::<Vec<_>>()
        );
    }
    if let Ok(spec) = std::env::var("SC_HIDE_COLS") {
        let cols: Vec<u32> = spec
            .split(',')
            .filter_map(|x| x.trim().parse::<u32>().ok())
            .filter(|c_col| *c_col > 0)
            .map(|c_col| c_col - 1)
            .collect();
        let c = host.core_mut();
        let sh = c.wb.sheet_mut(*c.sheet_idx);
        for col in &cols {
            sh.hidden_cols.insert(*col);
        }
        sh.layout_dirty = true;
        *c.doc_gen = c.doc_gen.wrapping_add(1);
        eprintln!(
            "[ui25] 隐藏列（1 基）{:?}",
            cols.iter().map(|col| col + 1).collect::<Vec<_>>()
        );
    }

    if std::env::var("SC_UNHIDE").is_ok() {
        host.set_unhide_open(true);
        let c = host.core_mut();
        eprintln!(
            "[unhide] 隐藏表={:?}",
            c.wb.sheets
                .iter()
                .filter(|s| s.hidden)
                .map(|s| s.name.clone())
                .collect::<Vec<_>>()
        );
    }

    // 无界面验收：SC_ACTIVE_SHEET=n 切到第 n 张表（0 起）
    if let Ok(v) = std::env::var("SC_ACTIVE_SHEET") {
        if let Ok(i) = v.parse::<usize>() {
            let c = host.core_mut();
            if i < c.wb.sheets.len() {
                *c.sheet_idx = i;
                eprintln!("[sheet] 切到 {i}（{}）", c.wb.sheets[i].name);
            }
        }
    }

    // 无界面验收：SC_VIEW_NEW=名字 存一个视图；SC_VIEW_SWITCH=n 切到第 n 个视图
    if let Ok(name) = std::env::var("SC_VIEW_NEW") {
        let v = host.view_capture(&name);
        let key = host.views_key();
        let total = {
            let views = &mut host.doc_mut().analysis.views;
            views.retain(|x| x.name != v.name);
            views.push(v);
            ui_prefs::save_views(&key, views);
            views.len()
        };
        *host.core_mut().status = format!("已保存视图「{name}」");
        eprintln!("[view] 新建「{name}」 共 {total} 个（文件 {key}）");
    }

    // 无界面验收：SC_VIEW_SWITCH=n 应用第 n 个视图（视图从本机按文件恢复）
    if let Ok(v) = std::env::var("SC_VIEW_SWITCH") {
        if let Ok(i) = v.parse::<usize>() {
            {
                let views = &host.doc_mut().analysis.views;
                eprintln!(
                    "[view] 载入 {} 个视图：{:?}",
                    views.len(),
                    views.iter().map(|x| x.name.clone()).collect::<Vec<_>>()
                );
            }
            host.view_apply(i);
            let zoom = host.doc_mut().view.zoom;
            let c = host.core_mut();
            eprintln!(
                "[view] 应用后 zoom={:.2} freeze={:?} sheet={} sel={:?}",
                zoom,
                c.wb.sheet(*c.sheet_idx).freeze,
                *c.sheet_idx,
                *c.sel
            );
        }
    }

    // 无界面验收：数据分析四件套
    if let Ok(spec) = std::env::var("SC_FORECAST") {
        let mut it = spec.split(',');
        let range = it.next().unwrap_or("").trim().to_string();
        let periods = it
            .next()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .unwrap_or(6);
        match host.forecast_run(&range, periods) {
            Ok(s) => eprintln!("[forecast] {s}"),
            Err(e) => eprintln!("[forecast] 失败：{e}"),
        }
    }
    if let Ok(spec) = std::env::var("SC_SUBTOTAL") {
        let v: Vec<&str> = spec.split(',').collect();
        if v.len() >= 3 {
            let f = match v.get(3).map(|s| s.trim()) {
                Some("avg") => sheetcore::subtotal::SubFn::Average,
                Some("count") => sheetcore::subtotal::SubFn::Count,
                Some("max") => sheetcore::subtotal::SubFn::Max,
                Some("min") => sheetcore::subtotal::SubFn::Min,
                _ => sheetcore::subtotal::SubFn::Sum,
            };
            match host.subtotal_run(v[0].trim(), v[1].trim(), v[2].trim(), f) {
                Ok(s) => eprintln!("[subtotal] {s}"),
                Err(e) => eprintln!("[subtotal] 失败：{e}"),
            }
        }
    }
    if let Ok(spec) = std::env::var("SC_FLASHFILL") {
        let v: Vec<&str> = spec.split(',').collect();
        if v.len() >= 3 {
            match host.flashfill_run(
                v[0].trim(),
                v[1].trim(),
                v[2].trim(),
                v.get(3).map(|s| s.trim()).unwrap_or(""),
            ) {
                Ok(s) => eprintln!("[flashfill] {s}"),
                Err(e) => eprintln!("[flashfill] 失败：{e}"),
            }
        }
    }
    if let Ok(spec) = std::env::var("SC_CONSOLIDATE") {
        // 函数;引用(用 | 分隔多行);行标签;列标签
        let v: Vec<&str> = spec.split(';').collect();
        if v.len() >= 2 {
            let f = match v[0].trim() {
                "avg" => sheetcore::consolidate::ConsFn::Average,
                "count" => sheetcore::consolidate::ConsFn::Count,
                "max" => sheetcore::consolidate::ConsFn::Max,
                "min" => sheetcore::consolidate::ConsFn::Min,
                _ => sheetcore::consolidate::ConsFn::Sum,
            };
            let src = v[1].replace('|', "\n");
            let row = v.get(2).map(|s| s.trim() != "0").unwrap_or(true);
            let col = v.get(3).map(|s| s.trim() != "0").unwrap_or(true);
            match host.consolidate_run(&src, f, row, col) {
                Ok(s) => eprintln!("[consolidate] {s}"),
                Err(e) => eprintln!("[consolidate] 失败：{e}"),
            }
        }
    }

    // 无界面验收：SC_OPEN_DIALOG=format/revision/xlink 直接开对话框截图
    match std::env::var("SC_OPEN_DIALOG").as_deref() {
        Ok("format") => {
            host.open_format_dialog();
            // 无界面视觉取证可指定页签；交互验收仍走真实点击。
            if let Ok(v) = std::env::var("SC_FMT_TAB") {
                host.set_fmt_tab(v.parse::<u8>().unwrap_or(0).min(5));
            }
        }
        Ok("revision") => host.set_rev_open(true),
        Ok("protect") => host.open_protect_sheet_dialog(),
        Ok("xlink") => host.set_xlink_dlg(true),
        Ok("find") => host.find_open_new_session(),
        Ok("cf") => host.set_cf_mgr(true),
        Ok("dv") => host.open_dv_dialog(),
        Ok("chart") => {
            host.set_chart_mgr(true);
            host.reload_charts();
        }
        Ok("ps") => host.set_paste_special(true),
        Ok("about") => host.set_about_open(true),
        Ok("share") => host.set_members_open(true),
        Ok("share_host") => {
            host.start_host();
            host.set_members_open(true);
        }
        Ok("spark") => host.spark_open_create(sheetcore::sparkline::SparkKind::Line),
        Ok("sparkedit") => host.spark_open_edit(),
        Ok("a11y") => {
            host.a11y_scan();
            host.set_a11y_open(true);
            let list = host.a11y_issues();
            eprintln!(
                "[a11y] {} 项：{:?}",
                list.len(),
                list.iter()
                    .take(4)
                    .map(|i| (i.sheet_name.clone(), i.kind.label(), i.detail.clone()))
                    .collect::<Vec<_>>()
            );
        }
        Ok("textbox") => {
            let idx = host.ensure_textbox_focus();
            host.tb_open_edit(idx);
        }
        Ok("symbol") => host.set_symbol_dlg(true),
        Ok("errors") => {
            if std::env::var("SC_ECOPTS").is_ok() {
                host.set_ec_options(true);
            }
            host.open_error_check();
            match std::env::var("SC_IGNORE").as_deref() {
                Ok("all") => {
                    let all: Vec<(u32, u32)> = host
                        .error_list_mut()
                        .iter()
                        .map(|i| (i.row, i.col))
                        .collect();
                    {
                        let c = host.core_mut();
                        let sh = c.wb.sheet_mut(*c.sheet_idx);
                        for k in &all {
                            sh.ignored_errors.insert(*k);
                        }
                        sh.ignored_errors_dirty = true;
                    }
                    let n = all.len();
                    host.error_list_mut().clear();
                    eprintln!("[ignore] all n={n}");
                }
                Ok("sel") => {
                    let (r, col, refreshed) = {
                        let c = host.core_mut();
                        let (r, col) = *c.sel;
                        let si = *c.sheet_idx;
                        {
                            let sh = c.wb.sheet_mut(si);
                            sh.ignored_errors.insert((r, col));
                            sh.ignored_errors_dirty = true;
                        }
                        (r, col, sheetcore::errors::scan_wb(c.wb, si))
                    };
                    *host.error_list_mut() = refreshed;
                    eprintln!("[ignore] sel={r},{col}");
                }
                Ok("reset") => {
                    let refreshed = {
                        let c = host.core_mut();
                        let si = *c.sheet_idx;
                        {
                            let sh = c.wb.sheet_mut(si);
                            sh.ignored_errors.clear();
                            sh.ignored_errors_dirty = true;
                        }
                        sheetcore::errors::scan_wb(c.wb, si)
                    };
                    let left = refreshed.len();
                    *host.error_list_mut() = refreshed;
                    eprintln!("[ignore] reset left={left}");
                }
                _ => {}
            }
        }
        Ok("goal") => {
            // SC_GOAL="目标格,可变格,目标值"，例如 SC_GOAL=A2,A1,150
            if let Ok(spec) = std::env::var("SC_GOAL") {
                let parts: Vec<&str> = spec.split(',').collect();
                if parts.len() == 3 {
                    let t = parse_addr(parts[0]);
                    let v = parse_addr(parts[1]);
                    let g = parts[2].trim().parse::<f64>();
                    if let (Some((tr, tc)), Some((vr, vc)), Ok(g)) = (t, v, g) {
                        match host.goal_seek_run(tr, tc, g, vr, vc) {
                            Ok(x) => eprintln!("[goal] ok x={x}"),
                            Err(e) => eprintln!("[goal] fail {e}"),
                        }
                    }
                }
            }
        }
        Ok("detail") => {
            // SC_DETAIL="r1,r2" 收/展这一段的明细；SC_DETAIL_HIDE=0 表示展开
            if let Ok(spec) = std::env::var("SC_DETAIL") {
                if let Some((r1, r2)) = parse_u32_pair(&spec) {
                    {
                        let c = host.core_mut();
                        *c.sel = (r1, 0);
                        *c.sel_end = (r2, 0);
                    }
                    let hide = std::env::var("SC_DETAIL_HIDE")
                        .map(|v| v != "0")
                        .unwrap_or(true);
                    host.toggle_detail(hide);
                    let c = host.core_mut();
                    let mut v: Vec<u32> = c
                        .wb
                        .sheet(*c.sheet_idx)
                        .hidden_rows_user
                        .iter()
                        .copied()
                        .collect();
                    v.sort();
                    eprintln!("[detail] {} hidden={v:?}", c.status);
                }
            }
        }
        Ok("zhpreview") => {
            // SC_SEL/SC_SEL2 定选区，SC_ZH_VARIANT=tw|hk 选变体
            if let (Ok(a), Ok(b)) = (std::env::var("SC_SEL"), std::env::var("SC_SEL2")) {
                if let (Some(s0), Some(s1)) = (parse_u32_pair(&a), parse_u32_pair(&b)) {
                    let c = host.core_mut();
                    *c.sel = s0;
                    *c.sel_end = s1;
                }
            }
            let all_sheets = std::env::var("SC_ZH_ALL").map(|v| v == "1").unwrap_or(false);
            let sheet = std::env::var("SC_ZH_SHEET").ok().and_then(|v| v.parse().ok());
            // 没显式指定就沿用记住的变体（不覆盖）
            let variant = std::env::var("SC_ZH_VARIANT").ok().map(|v| match v.as_str() {
                "tw" => sheetcore::zhconv::Variant::Taiwan,
                "hk" => sheetcore::zhconv::Variant::HongKong,
                _ => sheetcore::zhconv::Variant::Generic,
            });
            host.configure_zh_preview(all_sheets, sheet, variant);
            host.zh_preview_scan();
            let (diffs, active_variant) = host.open_zh_preview_dlg();
            eprintln!("[zhpreview] diffs={diffs} variant={active_variant:?}");
        }
        Ok("level") => {
            if let Ok(spec) = std::env::var("SC_LEVEL") {
                match parse_outline_level_spec(&spec) {
                    Ok((rows, k)) => {
                        host.set_outline_level(rows, k);
                        let c = host.core_mut();
                        eprintln!("[level] {} -> {}", spec, c.status);
                        let sh = c.wb.sheet(*c.sheet_idx);
                        let mut v: Vec<u32> = sh.hidden_rows_user.iter().copied().collect();
                        v.sort();
                        let mut w: Vec<u32> = sh.hidden_cols.iter().copied().collect();
                        w.sort();
                        eprintln!("[level] hidden_rows={v:?} hidden_cols={w:?}");
                    }
                    Err(err) => {
                        let c = host.core_mut();
                        *c.status = err.clone();
                        eprintln!("[level] 忽略无效参数 {spec:?} -> {err}");
                    }
                }
            }
        }
        Ok("outline_set") => {
            host.set_outline_set_dlg(true);
            if let Ok(spec) = std::env::var("SC_OUTLINE_PR") {
                let parts: Vec<&str> = spec.split(',').collect();
                if parts.len() >= 3 {
                    let (b, r, sym) = (
                        parts[0].trim() != "0",
                        parts[1].trim() != "0",
                        parts[2].trim() != "0",
                    );
                    let c = host.core_mut();
                    {
                        let sh = c.wb.sheet_mut(*c.sheet_idx);
                        sh.outline_summary_below = b;
                        sh.outline_summary_right = r;
                        sh.outline_symbols = sym;
                        sh.outline_pr_dirty = true;
                    }
                    // 当成一次编辑：否则后台重算的结果会把整份 wb 换回去
                    *c.doc_gen = c.doc_gen.wrapping_add(1);
                    c.wb.dirty = true;
                    eprintln!("[outline] below={b} right={r} symbols={sym}");
                }
            }
        }
        Ok("filterdd") => {
            // 打开 A 列的筛选下拉（截图/验收用）
            let col: u32 = std::env::var("SC_FILTER_COL")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            let need_filter = {
                let c = host.core_mut();
                c.wb.sheet(*c.sheet_idx).filters().next().is_none()
            };
            if need_filter {
                host.start_filter();
            }
            let target = {
                let c = host.core_mut();
                let sh = c.wb.sheet(*c.sheet_idx);
                sh.filter_at(c.sel.0, col)
                    .or_else(|| sh.filters().find(|f| (f.range.1..=f.range.3).contains(&col)))
                    .map(|f| f.range)
            };
            // SC_FILTER_CRIT="contains,甲" / "between,1,3"
            if let Ok(spec) = std::env::var("SC_FILTER_CRIT") {
                let mut it = spec.split(',');
                let op_s = it.next().unwrap_or("").trim().to_string();
                let v1 = it.next().unwrap_or("").trim().to_string();
                let v2 = it.next().map(|s| s.trim().to_string());
                let op = match op_s.as_str() {
                    "eq" => Some(sheetcore::sort_filter::CmpOp::Eq),
                    "ne" => Some(sheetcore::sort_filter::CmpOp::Ne),
                    "gt" => Some(sheetcore::sort_filter::CmpOp::Gt),
                    "ge" => Some(sheetcore::sort_filter::CmpOp::Ge),
                    "lt" => Some(sheetcore::sort_filter::CmpOp::Lt),
                    "le" => Some(sheetcore::sort_filter::CmpOp::Le),
                    "between" => Some(sheetcore::sort_filter::CmpOp::Between),
                    "contains" => Some(sheetcore::sort_filter::CmpOp::Contains),
                    "notcontains" => Some(sheetcore::sort_filter::CmpOp::NotContains),
                    "begins" => Some(sheetcore::sort_filter::CmpOp::Begins),
                    "ends" => Some(sheetcore::sort_filter::CmpOp::Ends),
                    _ => None,
                };
                if let Some(op) = op {
                    let crit = sheetcore::sort_filter::Criterion {
                        op,
                        val: v1,
                        val2: v2,
                        second: None,
                    };
                    {
                        let c = host.core_mut();
                        let sh = c.wb.sheet_mut(*c.sheet_idx);
                        if let Some(f) = target.and_then(|range| sh.filter_for_range_mut(range)) {
                            f.criteria.insert(col, crit);
                            f.allows.remove(&col);
                        }
                    }
                    host.recalc_filter_hidden();
                    let c = host.core_mut();
                    let n = c.wb.sheet(*c.sheet_idx).hidden_rows.len();
                    eprintln!("[filterdd] criteria {op_s} -> hidden={n}");
                    c.wb.dirty = true;
                }
            }
            if let Some(range) = target {
                let anchor = std::env::var("SC_FILTER_AT")
                    .ok()
                    .and_then(|s| {
                        let (x, y) = s.split_once(',')?;
                        Some(egui::pos2(x.trim().parse().ok()?, y.trim().parse().ok()?))
                    })
                    .unwrap_or(egui::pos2(240.0, 236.0));
                let search = std::env::var("SC_FILTER_Q").unwrap_or_default();
                let ops_open = std::env::var("SC_FILTER_OPS").is_ok_and(|v| v == "1");
                host.open_probe_filter_popup(
                    range,
                    col,
                    anchor,
                    search,
                    ops_open,
                    egui::pos2(482.0, 300.0),
                );
            }
        }
        Ok("proof") => {
            if std::env::var("SC_PROOF_SEL").map(|v| v == "1").unwrap_or(false) {
                if let (Ok(a), Ok(b)) = (std::env::var("SC_SEL"), std::env::var("SC_SEL2")) {
                    if let (Some(s0), Some(s1)) = (parse_u32_pair(&a), parse_u32_pair(&b)) {
                        let c = host.core_mut();
                        *c.sel = s0;
                        *c.sel_end = s1;
                    }
                }
                host.set_proof_only_sel(true);
            }
            host.open_proof();
            if let Ok(spec) = std::env::var("SC_PROOF_DBL") {
                if let Some((r, col)) = parse_u32_pair(&spec) {
                    host.proof_fix_cells(vec![(r, col)]);
                    let issues = host.proof_issues().len();
                    let status = host.core_mut().status.clone();
                    eprintln!(
                        "[proof] 双击修 {} -> issues={issues} status={status}",
                        cell_name(r, col)
                    );
                }
            }
            match std::env::var("SC_PROOF_FIX").as_deref() {
                Ok("all") => {
                    host.proof_apply_fix(false);
                    eprintln!("[proof] fixed all -> {}", host.core_mut().status);
                }
                Ok("sel") => {
                    host.proof_apply_fix(true);
                    eprintln!("[proof] fixed sel -> {}", host.core_mut().status);
                }
                _ => {}
            }
            let list = host.proof_issues();
            eprintln!(
                "[proof] issues={} first={:?}",
                list.len(),
                list.first().map(|i| (i.row, i.col, i.kind))
            );
        }
        Ok("zh") => {
            if let (Ok(sel), Ok(end)) = (std::env::var("SC_SEL"), std::env::var("SC_SEL2")) {
                if let (Some(s0), Some(s1)) = (parse_u32_pair(&sel), parse_u32_pair(&end)) {
                    let c = host.core_mut();
                    *c.sel = s0;
                    *c.sel_end = s1;
                }
            }
            let dir = std::env::var("SC_ZH").unwrap_or_default();
            match dir.as_str() {
                "tw" => host.zh_convert(true, sheetcore::zhconv::Variant::Taiwan),
                "hk" => host.zh_convert(true, sheetcore::zhconv::Variant::HongKong),
                "t" => host.zh_convert(true, sheetcore::zhconv::Variant::Generic),
                _ => host.zh_convert(false, sheetcore::zhconv::Variant::Generic),
            }
            eprintln!("[zh] {}", host.core_mut().status);
        }
        Ok("colgroup") => {
            if let Ok(spec) = std::env::var("SC_GROUP_COLS") {
                if let Some((c1, c2)) = parse_u32_pair(&spec) {
                    {
                        let c = host.core_mut();
                        *c.sel = (0, c1);
                        *c.sel_end = (1_048_575, c2);
                    }
                    host.group_selection();
                    if std::env::var("SC_COL_HIDE").is_ok() {
                        host.toggle_detail(true);
                    }
                    let c = host.core_mut();
                    eprintln!(
                        "[colgroup] {} cols={:?}",
                        c.status,
                        c.wb.sheet(*c.sheet_idx).col_levels.len()
                    );
                }
            }
        }
        Ok("addsheet") => {
            if let Ok(name) = std::env::var("SC_ADD_SHEET") {
                let mut sh = sheetcore::model::Sheet::new_blank(&name);
                sh.set(
                    0,
                    0,
                    Cell {
                        value: Value::Text("新表".into()),
                        formula: None,
                    },
                );
                let inserted = {
                    let c = host.core_mut();
                    let idx = c.wb.sheets.len();
                    if sheetcore::sheet_ops::insert_sheet(c.wb, idx, sh) {
                        *c.sheet_idx = idx;
                        true
                    } else {
                        false
                    }
                };
                if inserted {
                    host.finish_sheet_change();
                    let count = host.core_mut().wb.sheets.len();
                    eprintln!("[addsheet] ok {name} sheets={count}");
                } else {
                    eprintln!("[addsheet] fail {name}");
                }
            }
        }
        Ok("scen") => {
            host.set_scen_dlg(true);
            // SC_SCEN_ADD="名称:A1:B1" 保存方案；SC_SCEN_SHOW=名称 应用；SC_SCEN_SUMMARY=1 生成摘要
            if let Ok(spec) = std::env::var("SC_SCEN_ADD") {
                if let Some((name, range)) = spec.split_once(':') {
                    if let Some(r) = parse_rect(range) {
                        let c = host.core_mut();
                        let si = *c.sheet_idx;
                        let captured =
                            sheetcore::scenarios::capture(c.wb.sheet(si), name, "", r);
                        match captured {
                            Ok(sc) => {
                                let n = sc.cells.len();
                                let sh = c.wb.sheet_mut(si);
                                sh.scenarios.push(sc);
                                sh.scenarios_dirty = true;
                                eprintln!("[scen] added {name} cells={n}");
                            }
                            Err(err) => eprintln!("[scen] {err}"),
                        }
                    } else {
                        eprintln!("[scen] bad range {range}");
                    }
                }
            }
            if let Ok(name) = std::env::var("SC_SCEN_SHOW") {
                let found = {
                    let c = host.core_mut();
                    c.wb.sheet(*c.sheet_idx)
                        .scenarios
                        .iter()
                        .position(|sc| sc.name == name)
                };
                if let Some(i) = found {
                    host.show_scenario(i);
                    eprintln!("[scen] {}", host.scen_msg());
                } else {
                    eprintln!("[scen] not found {name}");
                }
            }
            if std::env::var("SC_SCEN_SUMMARY").is_ok() {
                let res = std::env::var("SC_SCEN_RESULTS").unwrap_or_default();
                match host.build_scenario_summary(&res) {
                    Ok(n) => eprintln!("[scen] summary sheet {n}"),
                    Err(e) => eprintln!("[scen] summary fail {e}"),
                }
            }
        }
        Ok("dtable") => {
            // SC_SEL=r,c 起点、SC_SEL2=r2,c2 终点
            if let (Ok(a1), Ok(a2)) = (std::env::var("SC_SEL"), std::env::var("SC_SEL2")) {
                if let (Some(s0), Some(s1)) = (parse_u32_pair(&a1), parse_u32_pair(&a2)) {
                    let c = host.core_mut();
                    *c.sel = s0;
                    *c.sel_end = s1;
                }
            }
            if let Ok(spec) = std::env::var("SC_DTABLE") {
                let mut it = spec.split(',');
                let col_in = it.next().and_then(parse_addr);
                let row_in = it.next().and_then(parse_addr);
                match host.data_table_run(row_in, col_in) {
                    Ok((label, n)) => eprintln!("[dtable] {label} filled {n}"),
                    Err(e) => eprintln!("[dtable] fail {e}"),
                }
            }
        }
        _ => {}
    }

    // 无界面验收：SC_REV_REVERT=N 撤回倒数第 N 条修订
    if let Ok(v) = std::env::var("SC_REV_REVERT") {
        if let Ok(n) = v.parse::<usize>() {
            let idx = host.doc_mut().audit.rev.len().saturating_sub(n.max(1));
            host.revert_revision(idx);
            eprintln!(
                "[rev] 撤回倒数第 {n} 条（索引 {idx}），共 {} 条",
                host.doc_mut().audit.rev.len()
            );
        }
    }

    if let Ok(font) = std::env::var("SC_FONT") {
        let font = font.trim().to_string();
        host.apply_style_probe(&|s| s.font = font.clone());
        eprintln!("[font] 选区已套用字体 {:?}", host.current_style().font);
    }

    // 无界面验收：SC_UNDERLINE=1 给选区加下划线（同样的 apply_style 通路）
    if std::env::var("SC_UNDERLINE").is_ok() {
        host.apply_style_probe(&|s| s.underline = true);
        eprintln!("[ul] 选区下划线={}", host.current_style().underline);
    }

    // 无界面验收：SC_DRAG=r1,c1,r2,c2,dr,dc[,copy] 直接走「拖动边框移动/复制」
    if let Ok(spec) = std::env::var("SC_DRAG") {
        let v: Vec<i64> = spec
            .split(',')
            .filter_map(|x| x.trim().parse::<i64>().ok())
            .collect();
        if v.len() >= 6 {
            {
                let c = host.core_mut();
                *c.sel = (v[0].max(0) as u32, v[1].max(0) as u32);
                *c.sel_end = (v[2].max(0) as u32, v[3].max(0) as u32);
            }
            let (dr, dc) = (v[4], v[5]);
            let mode = spec
                .split(',')
                .nth(6)
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            match mode.as_str() {
                "1" => host.copy_selection_by(dr, dc),
                "2" => host.shift_insert_by(dr, dc),
                _ => host.move_selection_by(dr, dc),
            }
            let c = host.core_mut();
            eprintln!("[drag] {spec} -> {}", c.status);
            let sh = c.wb.sheet(*c.sheet_idx);
            eprintln!(
                "[drag] 源A1={:?} 目标={:?}",
                sh.get(0, 0).map(|cell| cell.value.display()),
                sh.get(
                    (v[2].max(0) as i64 + dr).max(0) as u32,
                    (v[3].max(0) as i64 + dc).max(0) as u32
                )
                .map(|cell| cell.value.display())
            );
        }
    }

    // 无界面验收：SC_AUTOFIT="c:1" 或 "r:2"（0 基），跑自适应并打印前后尺寸
    if let Ok(spec) = std::env::var("SC_AUTOFIT") {
        let parts: Vec<&str> = spec.split(':').collect();
        if parts.len() == 2 {
            if let Ok(idx) = parts[1].trim().parse::<u32>() {
                let is_col = parts[0].trim() == "c";
                let before = {
                    let c = host.core_mut();
                    let sh = c.wb.sheet(*c.sheet_idx);
                    if is_col { sh.cols.size(idx) } else { sh.rows.size(idx) }
                };
                host.probes_mut().pending_autofit = Some((is_col, idx));
                eprintln!("[autofit] 登记 {spec} 原尺寸 {before:.0}");
            }
        }
    }

    // 无界面验收：SC_PRINT_TO=<打印机名> / SC_PRINT_COPIES=N
    // 走与“打印”按钮相同的 print_to_printer（PDF→一个 PrintDocument 作业）
    if let Ok(printer) = std::env::var("SC_PRINT_TO") {
        static PRINT_ONCE: std::sync::atomic::AtomicBool =
            std::sync::atomic::AtomicBool::new(false);
        if !PRINT_ONCE.swap(true, std::sync::atomic::Ordering::SeqCst) {
            let copies = std::env::var("SC_PRINT_COPIES")
                .ok()
                .and_then(|c| c.trim().parse::<u32>().ok())
                .map(|c| c.clamp(1, 99));
            host.set_print_job(printer, copies);
            host.print_to_printer();
            eprintln!("[print] {}", host.core_mut().status);
            if std::env::var("SC_PRINT_EXIT").is_ok() {
                std::process::exit(0);
            }
        }
    }

    // 无界面验收：SC_EXPORT_PDF=<路径> 走与导出对话框相同的函数
    if let Ok(out) = std::env::var("SC_EXPORT_PDF") {
        let p = PathBuf::from(&out);
        host.export_pdf_to(&p);
        if std::env::var("SC_EXPORT_PDF_EXIT").is_ok() {
            std::process::exit(0);
        }
    }

    if let Ok(out) = std::env::var("SC_SAVE") {
        let target = PathBuf::from(&out);
        // 基准沿用打开时的原文件（和另存为的语义一致），不覆盖 wb.path
        let wb_copy = host.core_mut().wb.clone();
        let ts = Instant::now();
        match sheetcore::xlsx::save_atomic(&target, &wb_copy) {
            Ok(()) => eprintln!(
                "[save] 测试钩子已存 {}（{}ms）",
                target.display(),
                ts.elapsed().as_millis()
            ),
            Err(e) => eprintln!("[save] 测试钩子失败 {e:#}"),
        }
    }
}

/// 无界面测试钩子：SC_LOCK=r,c 占住某格；SC_LOCK_TRY=r,c 反复尝试
pub(crate) fn lock_probe(host: &mut impl HeadlessProbeHost, ctx: &egui::Context) {
    let (Ok(kind), Ok(cell)) = (
        std::env::var("SC_LOCK").or_else(|_| std::env::var("SC_LOCK_TRY")),
        std::env::var("SC_LOCK_CELL"),
    ) else {
        return;
    };
    let _ = kind;
    let parts: Vec<u32> = cell.split(',').filter_map(|x| x.trim().parse().ok()).collect();
    if parts.len() != 2 {
        return;
    }
    {
        let c = host.core_mut();
        if !c.has_net || c.has_open_rx {
            return;
        }
    }
    if host.doc_mut().collab.my_lock.is_some() {
        // 测试钩子：占住 N 秒后主动放锁
        let hold: u64 = std::env::var("SC_LOCK_RELEASE_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(u64::MAX);
        if host.doc_mut().collab.lock_first_at.unwrap().elapsed().as_secs() >= hold {
            host.release_lock();
            if std::env::var("SC_LOCK").is_ok() {
                eprintln!("[lock] released");
                host.probes_mut().probe_done = true;
            }
        }
        return;
    }
    if host.probes_mut().probe_done {
        return;
    }
    {
        let collab = &mut host.doc_mut().collab;
        if collab.lock_first_at.is_none() {
            collab.lock_first_at = Some(Instant::now());
        }
        let delay: u64 = std::env::var("SC_LOCK_DELAY")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        if collab.lock_first_at.unwrap().elapsed().as_secs() < delay {
            ctx.request_repaint_after(std::time::Duration::from_millis(300));
            return;
        }
    }
    {
        let probes = host.probes_mut();
        if probes.probe_at.elapsed().as_secs() < 2 {
            ctx.request_repaint_after(std::time::Duration::from_millis(300));
            return;
        }
        probes.probe_at = Instant::now();
    }
    *host.core_mut().sel = (parts[0], parts[1]);
    host.begin_edit_for_lease_probe();
    ctx.request_repaint_after(std::time::Duration::from_millis(500));
}

/// 无界面自检：导入 CSV + 刷新
pub(crate) fn b4_probe(host: &mut impl HeadlessProbeHost) {
    if std::env::var("SC_B4").is_ok() {
        run_csv_refresh_probe(host);
    }
}

pub(crate) fn run_csv_refresh_probe(host: &mut impl HeadlessProbeHost) {
    if host.core_mut().has_open_rx || host.probes_mut().b4_done {
        return;
    }
    let Some(dir) = probe_dir() else { return };
    host.probes_mut().b4_done = true;
    {
        let c = host.core_mut();
        *c.sel = (0, 0);
        *c.sel_end = (0, 0);
    }
    let csv = dir.join("import.csv");
    host.import_csv_from(&csv);
    host.finish_csv_probe();
    {
        let c = host.core_mut();
        eprintln!("[B4] {}", c.status);
        let sh = c.wb.sheet(*c.sheet_idx);
        for r in 0..4 {
            let row: Vec<String> = (0..3)
                .map(|col| sh.get(r, col).map(|x| x.value.display()).unwrap_or_default())
                .collect();
            eprintln!("[B4] 第{}行 {:?}", r + 1, row);
        }
    }
    // 改文件再刷新
    let _ = std::fs::write(&csv, "姓名,部门,金额\r\n赵六,财务,900\r\n");
    host.refresh_import();
    host.finish_csv_probe();
    let out = dir.join("b4_out.xlsx");
    let _ = std::fs::remove_file(&out);
    {
        let c = host.core_mut();
        let v = c
            .wb
            .sheet(*c.sheet_idx)
            .get(1, 0)
            .map(|x| x.value.display())
            .unwrap_or_default();
        eprintln!("[B4] 刷新后 A2={v} 状态={}", c.status);
        eprintln!("[B4] 数据源 {} 个", c.wb.sources.len());

        // 存盘再重开：数据源应当还在，刷新能力才谈得上"持久"
        if let Err(e) = sheetcore::xlsx::save_atomic(&out, c.wb) {
            eprintln!("[B4] 存盘失败: {e:#}");
            return;
        }
        // 挂查询表（必须在文件写完之后，和手动流程一致）
        c.wb.path = Some(out.clone());
    }
    host.attach_query_tables();
    eprintln!("[B4] {}", host.core_mut().status);
    match sheetcore::xlsx::load(&out) {
        Ok(back) => eprintln!(
            "[B4] 重开后数据源={} 首个={:?}",
            back.sources.len(),
            back.sources
                .first()
                .map(|s| format!("{:?} {}", s.kind, s.rows * s.cols))
        ),
        Err(e) => eprintln!("[B4] 重开失败: {e:#}"),
    }
}

/// 无界面自检：图表改颜色/轴标题 → 写盘 → 重读
pub(crate) fn d3_probe(host: &mut impl HeadlessProbeHost) {
    if std::env::var("SC_D3").is_err() || host.core_mut().has_open_rx || host.probes_mut().d3_done {
        return;
    }
    host.probes_mut().d3_done = true;
    let charts = {
        let c = host.core_mut();
        c.wb.sheet(*c.sheet_idx).charts.clone()
    };
    let Some(mut ch) = charts.first().cloned() else {
        eprintln!("[D3] 当前表没有图表");
        return;
    };
    ch.axis_x = "季度".into();
    ch.axis_y = "销量".into();
    if let Some(s0) = ch.series.first_mut() {
        s0.color = Some([0xE0, 0x4A, 0x2F]);
    }
    ch.y_min = Some(0.0);
    ch.y_max = Some(600.0);
    eprintln!("[D3] 改前 part={:?} 系列={}", ch.part, ch.series.len());
    host.commit_chart(ch);
    let c = host.core_mut();
    eprintln!("[D3] 提交状态={}", c.status);
    if let Some(path) = c.wb.path.clone() {
        match sheetcore::charts::load_charts(&path, &c.wb.sheet(*c.sheet_idx).name) {
            Ok(list) => {
                for ch_item in list.iter().take(1) {
                    eprintln!(
                        "[D3] 重读 轴X={:?} 轴Y={:?} ymax={:?} 首色={:?}",
                        ch_item.axis_x,
                        ch_item.axis_y,
                        ch_item.y_max,
                        ch_item.series.first().and_then(|s| s.color)
                    );
                }
            }
            Err(e) => eprintln!("[D3] 重读失败 {e:#}"),
        }
    }
}

/// 无界面自检：选区转表格 + 结构化引用 + 存盘
pub(crate) fn b1_probe(host: &mut impl HeadlessProbeHost) {
    if std::env::var("SC_B1").is_err() || host.core_mut().has_open_rx || host.probes_mut().b1_done {
        return;
    }
    let Some(dir) = probe_dir() else { return };
    host.probes_mut().b1_done = true;
    {
        let c = host.core_mut();
        *c.sel = (0, 0);
        *c.sel_end = (5, 2);
    }
    host.make_table();
    let c = host.core_mut();
    eprintln!("[B1] {}", c.status);
    let t = c.wb.sheet(*c.sheet_idx).tables.first().cloned();
    eprintln!(
        "[B1] 表格={:?}",
        t.as_ref()
            .map(|x| (x.name.clone(), x.range, x.columns.clone()))
    );
    let name = t.map(|x| x.name).unwrap_or_else(|| "Table1".into());
    let si = *c.sheet_idx;
    let v = sheetcore::formula::eval_formula(c.wb, si, &format!("=SUM({name}[金额])"));
    eprintln!("[B1] SUM({name}[金额]) = {v:?}");
    let out = dir.join("b1_out.xlsx");
    let _ = std::fs::remove_file(&out);
    match sheetcore::xlsx::save_atomic(&out, c.wb) {
        Ok(_) => eprintln!("[B1] 存盘后表格={:?}", sheetcore::table::load(&out)),
        Err(e) => eprintln!("[B1] 保存失败 {e:#}"),
    }
}

/// 无界面自检：Ctrl+Shift+Enter 数组公式 → 存盘带 t="array"
pub(crate) fn b3_probe(host: &mut impl HeadlessProbeHost) {
    if std::env::var("SC_B3").is_err() || host.core_mut().has_open_rx || host.probes_mut().b3_done {
        return;
    }
    let Some(dir) = probe_dir() else { return };
    host.probes_mut().b3_done = true;
    {
        let c = host.core_mut();
        *c.sel = (1, 1);
        *c.sel_end = (1, 3);
    }
    host.begin_edit_with(Some("=SUM(A1:A3*C1:C3)".to_string()));
    host.set_cse_pending(true);
    host.commit_edit(None);
    let c = host.core_mut();
    let si = *c.sheet_idx;
    eprintln!("[B3] 状态={} 数组={:?}", c.status, c.wb.sheet(si).arrays);
    let out = dir.join("b3_out.xlsx");
    let _ = std::fs::remove_file(&out);
    match sheetcore::xlsx::save_atomic(&out, c.wb) {
        Ok(_) => {
            let found = sheetcore::arr::scan(&out);
            eprintln!("[B3] 存盘后数组={found:?}");
            let b2 = c.wb.sheet(si).get(1, 1).map(|cell| cell.value.display());
            let c2 = c.wb.sheet(si).get(1, 2).map(|cell| cell.value.display());
            eprintln!("[B3] B2={b2:?} C2={c2:?}");
        }
        Err(e) => eprintln!("[B3] 保存失败 {e:#}"),
    }
}

/// 无界面自检：成员列表内容（谁在线、在哪个格）
pub(crate) fn c2_probe(host: &mut impl HeadlessProbeHost) {
    if std::env::var("SC_C2").is_err() {
        return;
    }
    {
        let c = host.core_mut();
        if !c.has_net || c.app_t0.elapsed().as_secs() < 6 {
            return;
        }
    }
    if host.probes_mut().c2_done {
        return;
    }
    host.probes_mut().c2_done = true;
    let collab = &host.doc_mut().collab;
    let mut members: Vec<String> = Vec::new();
    for (site, name, _) in collab.peers_list.iter() {
        let pos = collab
            .remote
            .get(site)
            .map(|(_, _, _, r, col, _, _)| format!("({r},{col})"));
        members.push(format!("{name}#{site}@{pos:?}"));
    }
    eprintln!("[C2] 成员 {} 人: {:?}", members.len(), members);
}

/// 无界面自检：圈释无效 + 输入提示
pub(crate) fn b6_probe(host: &mut impl HeadlessProbeHost, ctx: &egui::Context) {
    if std::env::var("SC_B6").is_err() || host.core_mut().has_open_rx || host.probes_mut().b6_done {
        return;
    }
    host.probes_mut().b6_done = true;
    host.doc_mut().analysis.circle_invalid = true;
    *host.invalid_cache_mut().0 = u64::MAX;
    host.compute_invalid();
    let mut cells: Vec<(u32, u32)> = host.invalid_cache_mut().1.iter().copied().collect();
    cells.sort();
    eprintln!("[B6] 无效格 {:?}", cells);
    // 选中 A2 看提示
    let c = host.core_mut();
    *c.sel = (1, 0);
    *c.sel_end = (1, 0);
    let dv = sheetcore::dv::find(&c.wb.sheet(*c.sheet_idx).dv, 1, 0);
    eprintln!(
        "[B6] A2 提示 = {:?} / {:?}",
        dv.as_ref().map(|d| d.prompt_title.clone()),
        dv.as_ref().map(|d| d.prompt_msg.clone())
    );
    let _ = ctx;
}

/// 无界面自检：条件格式管理器（描述文本 + 删规则 + 调顺序）
pub(crate) fn b5_probe(host: &mut impl HeadlessProbeHost) {
    if std::env::var("SC_B5").is_err() || host.core_mut().has_open_rx || host.probes_mut().b5_done {
        return;
    }
    host.probes_mut().b5_done = true;
    let c = host.core_mut();
    let si = *c.sheet_idx;
    let before: Vec<String> = c
        .wb
        .sheet(si)
        .cf
        .blocks
        .iter()
        .flat_map(|b| b.rules.iter().map(|r| r.kind.describe()))
        .collect();
    eprintln!("[B5] 原有 {} 条规则: {:?}", before.len(), before);
    // 删第一条规则
    {
        let sheet = c.wb.sheet_mut(si);
        if let Some(b) = sheet.cf.blocks.first_mut() {
            if !b.rules.is_empty() {
                b.rules.remove(0);
            }
        }
        sheet.cf.blocks.retain(|b| !b.rules.is_empty());
        sheet.cf_dirty = true;
    }
    let after: Vec<String> = c
        .wb
        .sheet(si)
        .cf
        .blocks
        .iter()
        .flat_map(|b| b.rules.iter().map(|r| r.kind.describe()))
        .collect();
    eprintln!("[B5] 删除后 {} 条: {:?}", after.len(), after);
    // 调顺序
    let n = c.wb.sheet(si).cf.blocks.len();
    if n >= 2 {
        let first_range = c.wb.sheet(si).cf.blocks[0].ranges.clone();
        c.wb.sheet_mut(si).cf.blocks.swap(0, 1);
        let new_first = c.wb.sheet(si).cf.blocks[0].ranges.clone();
        eprintln!(
            "[B5] 交换后首块区域 {:?} -> 原第二块 {:?}",
            first_range, new_first
        );
    }
}

/// 无界面自检：A 组（剪贴板/查找替换/工作表）
pub(crate) fn a_group_probe(host: &mut impl HeadlessProbeHost, ctx: &egui::Context) {
    if std::env::var("SC_A_TEST").is_err()
        || host.core_mut().has_open_rx
        || host.probes_mut().a_done
    {
        return;
    }
    host.probes_mut().a_done = true;
    // 剪贴板：A1:B2 -> D1
    {
        let c = host.core_mut();
        *c.sel = (0, 0);
        *c.sel_end = (1, 1);
    }
    host.clip_copy(false, ctx);
    {
        let c = host.core_mut();
        *c.sel = (0, 3);
        *c.sel_end = (0, 3);
    }
    host.clip_paste(false, None);
    let pasted = {
        let c = host.core_mut();
        let sh = c.wb.sheet(*c.sheet_idx);
        format!(
            "{}/{}/{}/{}",
            sh.get(0, 3).map(|cell| cell.value.display()).unwrap_or_default(),
            sh.get(0, 4).map(|cell| cell.value.display()).unwrap_or_default(),
            sh.get(1, 3).map(|cell| cell.value.display()).unwrap_or_default(),
            sh.get(1, 4).map(|cell| cell.value.display()).unwrap_or_default()
        )
    };
    // 查找替换
    host.set_find_replace_terms("研发".into(), "技术".into());
    host.replace_all();
    let (replaced, status_find, before, original) = {
        let c = host.core_mut();
        let replaced = c
            .wb
            .sheet(*c.sheet_idx)
            .get(1, 1)
            .map(|cell| cell.value.display())
            .unwrap_or_default();
        let original: std::collections::HashSet<_> =
            c.wb.sheets.iter().map(|s| s.identity).collect();
        (replaced, c.status.clone(), c.wb.sheets.len(), original)
    };
    // 新增、移动与删除都走现有命令。禁止在新增被拒绝后改动原表。
    host.add_sheet();
    let created = {
        let c = host.core_mut();
        if c.wb.sheets.len() == before + 1 {
            c.wb.sheets
                .iter()
                .enumerate()
                .find(|(_, s)| !original.contains(&s.identity))
                .map(|(idx, s)| (idx, s.identity, s.name.clone()))
        } else {
            None
        }
    };
    let (new_name, moved_to) = if let Some((idx, id, name)) = created {
        host.move_sheet(idx, -1);
        let pos = host.core_mut().wb.sheets.iter().position(|s| s.identity == id);
        if let Some(i) = pos {
            host.delete_sheet(i);
        }
        (name, pos.map_or_else(|| "未找到新表".to_owned(), |i| i.to_string()))
    } else {
        ("新增失败".to_string(), "未移动".to_string())
    };
    // 数据工具：排序 / 删除重复 / 分列（先回到第一张表，前面动过工作表）
    {
        let c = host.core_mut();
        *c.sheet_idx = 0;
        *c.sel = (0, 0);
        *c.sel_end = (5, 2);
    }
    host.run_probe_sort();
    {
        let c = host.core_mut();
        let sh = c.wb.sheet(*c.sheet_idx);
        let order: Vec<String> = (1..=5)
            .map(|r| sh.get(r, 1).map(|cell| cell.value.display()).unwrap_or_default())
            .collect();
        eprintln!("[B2] 排序后部门列={order:?}");
    }
    host.run_dedup();
    {
        let c = host.core_mut();
        eprintln!("[B2] 去重状态={}", c.status);
        // 分列：D 列写 "甲,1" 再拆
        c.wb.sheet_mut(*c.sheet_idx).set(
            0,
            3,
            Cell {
                value: Value::Text("甲,1".into()),
                formula: None,
            },
        );
        *c.sel = (0, 3);
        *c.sel_end = (0, 3);
    }
    host.run_probe_split();
    {
        let c = host.core_mut();
        let si = *c.sheet_idx;
        let a = c.wb.sheet(si).get(0, 3).map(|cell| cell.value.display()).unwrap_or_default();
        let b = c.wb.sheet(si).get(0, 4).map(|cell| cell.value.display()).unwrap_or_default();
        eprintln!("[B2] 分列后 D1={a} E1={b}");
        // 填充：1,2 拉到第 6 行应为 3,4,5,6
        c.wb.sheet_mut(si).set(
            8,
            0,
            Cell {
                value: Value::Number(1.0),
                formula: None,
            },
        );
        c.wb.sheet_mut(si).set(
            9,
            0,
            Cell {
                value: Value::Number(2.0),
                formula: None,
            },
        );
        *c.sel = (8, 0);
        *c.sel_end = (9, 0);
    }
    host.fill_to(13, true);
    let filled: Vec<String> = {
        let c = host.core_mut();
        let sh = c.wb.sheet(*c.sheet_idx);
        (8..=13)
            .map(|r| sh.get(r, 0).map(|cell| cell.value.display()).unwrap_or_default())
            .collect()
    };
    host.autofit_col(ctx, 0);
    let c = host.core_mut();
    let w = c.wb.sheet(*c.sheet_idx).cols.size(0);
    eprintln!(
        "[A] 填充={filled:?} 列宽={w:.0} 粘贴={pasted} 替换后B2={replaced} ({status_find}) 表数 {before}->{} 新表={new_name} 移动后位置={moved_to}",
        c.wb.sheets.len()
    );
}

/// 无界面自检：打开宏窗口并打印读到的模块
pub(crate) fn macro_probe(host: &mut impl HeadlessProbeHost) {
    if std::env::var("SC_MACRO").is_err()
        || host.core_mut().has_open_rx
        || host.probes_mut().macro_done
    {
        return;
    }
    host.probes_mut().macro_done = true;
    host.open_macro_view();
    if let Some(mods) = host.macro_modules() {
        for m in mods {
            eprintln!(
                "[macro] {} [{}] {} 行，首行={:?}",
                m.name,
                m.kind,
                m.lines,
                m.source.lines().next().unwrap_or("")
            );
        }
    } else {
        eprintln!("[macro] 没有读到模块（状态={}）", host.core_mut().status);
    }
}

/// 无界面自检：在顶部插两行，验证协作同步
pub(crate) fn struct_probe(host: &mut impl HeadlessProbeHost) {
    if std::env::var("SC_STRUCT_TEST").is_err()
        || host.core_mut().has_open_rx
        || host.probes_mut().struct_done
    {
        return;
    }
    host.probes_mut().struct_done = true;
    host.structural(sheetcore::structural::Structural::InsertRows { at: 0, n: 2 });
    eprintln!("[struct] 已插入 2 行");
}

/// 无界面自检：给 B2 加粗并广播，用来验格式同步
pub(crate) fn style_probe(host: &mut impl HeadlessProbeHost) {
    if std::env::var("SC_STYLE_TEST").is_err()
        || host.core_mut().has_open_rx
        || host.probes_mut().style_done
    {
        return;
    }
    host.probes_mut().style_done = true;
    {
        let c = host.core_mut();
        *c.sel = (1, 1);
        *c.sel_end = (1, 1);
    }
    host.apply_style_probe(&|st| st.bold = true);
    eprintln!("[style] 已加粗 B2 并广播");
}

/// 无界面自检：按 XML 命令直接触发一次（截图验证功能区连线用）
pub(crate) fn ribbon_probe(host: &mut impl HeadlessProbeHost, ctx: &egui::Context) {
    if host.probes_mut().ribbon_probe_done || host.core_mut().has_open_rx {
        return;
    }
    if let Ok(v) = std::env::var("SC_RIBBON_SEL") {
        let n: Vec<u32> = v.split(',').filter_map(|x| x.trim().parse().ok()).collect();
        if n.len() == 4 {
            let c = host.core_mut();
            *c.sel = (n[0], n[1]);
            *c.sel_end = (n[2], n[3]);
        }
    }
    if let Ok(list) = std::env::var("SC_RIBBON_ACTION") {
        host.probes_mut().ribbon_probe_done = true;
        for one in list.split(';').filter(|s| !s.is_empty()) {
            host.ribbon_action(one, ctx);
            if std::env::var("SC_RIBBON_LOG").is_ok() {
                let c = host.core_mut();
                eprintln!(
                    "[ribbon] 动作 {one} → 状态「{}」 表格 {} 个",
                    c.status,
                    c.wb.sheet(*c.sheet_idx).tables.len()
                );
            }
        }
    }
    if std::env::var("SC_RIBBON_CHART").is_ok() {
        host.probes_mut().ribbon_probe_done = true;
        let found = {
            let c = host.core_mut();
            c.wb.sheets
                .iter()
                .enumerate()
                .find(|(_, sh)| !sh.charts.is_empty())
                .map(|(i, _)| i)
        };
        if let Some(i) = found {
            *host.core_mut().sheet_idx = i;
            host.set_canvas_focus(CanvasFocus::Chart(0));
            host.set_ribbon_tab(101);
        } else {
            eprintln!("[ribbon] 整簿没有图表");
        }
    }
    if let Ok(id) = std::env::var("SC_RIBBON_ITEMS") {
        host.probes_mut().ribbon_probe_done = true;
        if !host.open_ribbon_dropdown(&id, egui::pos2(200.0, 200.0)) {
            eprintln!("[ribbon] 找不到下拉 {id}");
        }
    }
    if let Ok(m) = std::env::var("SC_RIBBON_MENU") {
        host.probes_mut().ribbon_probe_done = true;
        if std::env::var("SC_SEED_CLIP").is_ok() && host.clip_slot_mut().is_none() {
            let seeded = {
                let c = host.core_mut();
                let si = *c.sheet_idx;
                let sh = c.wb.sheet(si);
                let mut cells = Vec::new();
                for r in 0..=1u32 {
                    let mut row = Vec::new();
                    for col in 0..=1u32 {
                        let cell = sh
                            .get(r, col)
                            .map(|cell| cell.into_owned())
                            .unwrap_or_else(|| Cell {
                                value: Value::Text(cell_name(r, col).into()),
                                formula: None,
                            });
                        let st = sh.style_of(r, col);
                        row.push((cell, st));
                    }
                    cells.push(row);
                }
                Clip {
                    deferred: None,
                    sheet: si,
                    source_rows: None,
                    source_cols: None,
                    rect: (0, 0, 1, 1),
                    cells,
                    merges: Vec::new(),
                    cut: false,
                }
            };
            *host.clip_slot_mut() = Some(seeded);
        }
        let (menu_id, pos) = if let Some((id_part, xy)) = m.split_once('@') {
            let mut parts = xy.split(',').filter_map(|s| s.trim().parse::<f32>().ok());
            let x = parts.next().unwrap_or(200.0);
            let y = parts.next().unwrap_or(184.0);
            (id_part.to_string(), egui::pos2(x, y))
        } else {
            let p = match m.as_str() {
                "PasteMenu" => egui::pos2(12.0, 184.0),
                "ConditionalFormatting" => egui::pos2(670.0, 184.0),
                "FormatAsTable" => egui::pos2(730.0, 184.0),
                "FormatMenu" => egui::pos2(920.0, 184.0),
                "FillMenu" => egui::pos2(980.0, 158.0),
                "FindSelect" => egui::pos2(1130.0, 184.0),
                "ChartMenu" => egui::pos2(260.0, 184.0),
                _ => egui::pos2(200.0, 184.0),
            };
            (m, p)
        };
        let sub_id = std::env::var("SC_RIBBON_SUB").ok();
        if !host.open_ribbon_menu(&menu_id, pos, sub_id.as_deref()) {
            eprintln!("[ribbon] 找不到菜单 {menu_id}");
        }
    }
}

/// `SC_UNDO_TEST` 单阶段单元格快照（显式区分显示值、`authored_input` 与样式，空格不 panic）。
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct UndoProbeCellSnap {
    pub(crate) value: Value,
    pub(crate) authored_input: Option<Cell>,
    pub(crate) style: sheetcore::style::CellStyle,
}

/// `SC_UNDO_TEST` 全流程验证报告（编辑 → 撤销 → 重做 → 样式 → 撤销 → 真实清除 → 撤销 → 重做）。
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct UndoProbeReport {
    pub(crate) initial: UndoProbeCellSnap,
    pub(crate) after_edit: UndoProbeCellSnap,
    pub(crate) after_edit_undo: UndoProbeCellSnap,
    pub(crate) after_edit_redo: UndoProbeCellSnap,
    pub(crate) after_style: UndoProbeCellSnap,
    pub(crate) after_style_undo: UndoProbeCellSnap,
    pub(crate) after_clear: UndoProbeCellSnap,
    pub(crate) after_clear_undo: UndoProbeCellSnap,
    pub(crate) after_clear_redo: UndoProbeCellSnap,
    pub(crate) undo_depth: (usize, usize),
    pub(crate) ok: bool,
}

fn capture_undo_probe_cell(
    host: &mut impl HeadlessProbeHost,
    r: u32,
    col: u32,
) -> UndoProbeCellSnap {
    let c = host.core_mut();
    let sh = c.wb.sheet(*c.sheet_idx);
    let value = sh.value(r, col);
    let authored_input = sh.authored_input(r, col).map(|cow| cow.into_owned());
    let st_idx = sh.style_of(r, col);
    let style = c.wb.styles.get(st_idx).clone();
    UndoProbeCellSnap {
        value,
        authored_input,
        style,
    }
}

/// 执行无界面撤销/重做/格式/真实清除自检并返回各阶段快照。
pub(crate) fn run_undo_probe_steps(host: &mut impl HeadlessProbeHost) -> UndoProbeReport {
    let (r, col) = (1u32, 1u32);
    let initial = capture_undo_probe_cell(host, r, col);
    // 1) 编辑
    {
        let c = host.core_mut();
        *c.sel = (r, col);
        *c.sel_end = (r, col);
    }
    host.set_editing_buf("999".into());
    host.commit_edit(None);
    let after_edit = capture_undo_probe_cell(host, r, col);
    // 2) 撤销编辑
    host.do_undo(false);
    let after_edit_undo = capture_undo_probe_cell(host, r, col);
    // 3) 重做编辑
    host.do_undo(true);
    let after_edit_redo = capture_undo_probe_cell(host, r, col);
    // 4) 格式：加粗后撤销
    {
        let c = host.core_mut();
        *c.sel = (r, col);
        *c.sel_end = (r, col);
    }
    host.apply_style_probe(&|st| st.bold = !st.bold);
    let after_style = capture_undo_probe_cell(host, r, col);
    host.do_undo(false);
    let after_style_undo = capture_undo_probe_cell(host, r, col);
    // 5) 走真实清除内容命令（`clear_selection`），生成真实事务与撤销记录，再验证撤销与重做
    {
        let c = host.core_mut();
        *c.sel = (r, col);
        *c.sel_end = (r, col);
    }
    host.clear_selection();
    let after_clear = capture_undo_probe_cell(host, r, col);
    host.do_undo(false);
    let after_clear_undo = capture_undo_probe_cell(host, r, col);
    host.do_undo(true);
    let after_clear_redo = capture_undo_probe_cell(host, r, col);

    let undo_depth = host.core_mut().undo.depth();
    let expected_edit_input = Some(Cell {
        value: Value::Number(999.0),
        formula: None,
    });
    let ok = after_edit.value == Value::Number(999.0)
        && after_edit.authored_input == expected_edit_input
        && after_edit.style == initial.style
        && after_edit_undo == initial
        && after_edit_redo == after_edit
        && after_style.style.bold == !initial.style.bold
        && after_style.value == after_edit.value
        && after_style.authored_input == after_edit.authored_input
        && after_style_undo == after_edit
        && after_clear.value == Value::Empty
        && after_clear.authored_input.is_none()
        && after_clear.style == initial.style
        && after_clear_undo == after_edit
        && after_clear_redo == after_clear;

    UndoProbeReport {
        initial,
        after_edit,
        after_edit_undo,
        after_edit_redo,
        after_style,
        after_style_undo,
        after_clear,
        after_clear_undo,
        after_clear_redo,
        undo_depth,
        ok,
    }
}

/// 无界面自检：编辑 → 撤销 → 重做 → 格式撤销 → 真实清除 → 撤销 → 重做
pub(crate) fn undo_probe(host: &mut impl HeadlessProbeHost) {
    if std::env::var("SC_UNDO_TEST").is_err()
        || host.core_mut().has_open_rx
        || host.probes_mut().probe_done
    {
        return;
    }
    host.probes_mut().probe_done = true;
    let report = run_undo_probe_steps(host);
    if !report.ok {
        *host.core_mut().status = "SC_UNDO_TEST 校验失败：撤销/重做/清除状态与预期不符".into();
    }
    eprintln!(
        "[undo] ok={} 原值={:?} 编辑后={:?} 撤销后={:?} 重做后={:?} 加粗={} 撤销后={} 清除后={:?} 清除撤销={:?} 清除重做={:?} 深度={:?}",
        report.ok,
        report.initial.value.display(),
        report.after_edit.value.display(),
        report.after_edit_undo.value.display(),
        report.after_edit_redo.value.display(),
        report.after_style.style.bold,
        report.after_style_undo.style.bold,
        report.after_clear.value.display(),
        report.after_clear_undo.value.display(),
        report.after_clear_redo.value.display(),
        report.undo_depth
    );
}

/// 自检：用本机 Excel 跑一个宏
pub(crate) fn macro_run_probe(host: &mut impl HeadlessProbeHost) {
    let Ok(name) = std::env::var("SC_RUNMACRO") else {
        return;
    };
    if host.core_mut().has_open_rx || host.probes_mut().macro_ran {
        return;
    }
    host.probes_mut().macro_ran = true;
    host.run_macro_via_excel(&name);
    let c = host.core_mut();
    eprintln!("[MACRO] {}", c.status);
    if let Some(p) = c.wb.path.clone() {
        if let Ok(back) = sheetcore::xlsx::load(&p) {
            eprintln!(
                "[MACRO] A1={}",
                back.sheet(0)
                    .get(0, 0)
                    .map(|cell| cell.value.display())
                    .unwrap_or_default()
            );
        }
    }
}

/// 自检：多标签
pub(crate) fn tabs_probe(host: &mut impl HeadlessProbeHost) {
    let pending = *host.workspace_tabs_mut().0;
    if let Some(idx) = pending {
        if !host.core_mut().has_open_rx {
            let (pending_slot, active_tab, tab_count) = host.workspace_tabs_mut();
            *pending_slot = None;
            eprintln!("[tabs] 切回前 标签数={tab_count} 活动={active_tab}");
            host.switch_tab(idx);
            let (_, new_active, _) = host.workspace_tabs_mut();
            let title = host.tab_title(new_active);
            let path = host.core_mut().wb.path.clone();
            eprintln!("[tabs] 切回后 活动={new_active} 文档={path:?} 标题={title}");
        }
    }
    if host.probes_mut().tabs_done {
        return;
    }
    if let Ok(p) = std::env::var("SC_TABS") {
        if host.core_mut().has_open_rx || p.is_empty() {
            return;
        }
        host.probes_mut().tabs_done = true;
        let active_tab = host.workspace_tabs_mut().1;
        let path = host.core_mut().wb.path.clone();
        eprintln!("[tabs] 当前标签 {active_tab} 文档 {path:?}");
        host.open_in_new_tab(PathBuf::from(p));
        if let Ok(idx) = std::env::var("SC_SWITCH_TAB") {
            *host.workspace_tabs_mut().0 = idx.parse().ok();
        }
        return;
    }
    if let Ok(idx) = std::env::var("SC_SWITCH_TAB") {
        if host.core_mut().has_open_rx {
            return;
        }
        host.probes_mut().tabs_done = true;
        let i: usize = idx.parse().unwrap_or(0);
        let (_, active_tab, tab_count) = host.workspace_tabs_mut();
        let before_path = host.core_mut().wb.path.clone();
        eprintln!(
            "[tabs] 切换前 标签数={tab_count} 活动={active_tab} 文档={before_path:?}"
        );
        host.switch_tab(i);
        let (_, new_active, _) = host.workspace_tabs_mut();
        let title = host.tab_title(new_active);
        let after_path = host.core_mut().wb.path.clone();
        eprintln!("[tabs] 切换后 活动={new_active} 文档={after_path:?} 标题={title}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::TestEnv;

    struct MockProbeHost {
        wb: Workbook,
        undo: sheetcore::undo::UndoStack,
        sheet_idx: usize,
        sel: (u32, u32),
        sel_end: (u32, u32),
        doc_gen: u64,
        status: String,
        doc: DocState,
        probes: ProbeState,
        tb_sel: Option<usize>,
        pic_sel: Option<usize>,
        chart_sel: Option<usize>,
        canvas_focus: CanvasFocus,
        pending_tab_switch: Option<usize>,
        active_tab: usize,
        tab_count: usize,
        clip: Option<Clip>,
        invalid_gen: u64,
        invalid_cells: BTreeSet<(u32, u32)>,
        error_list: Vec<sheetcore::errors::Issue>,
        switched_to: Vec<usize>,
        opened_tabs: Vec<PathBuf>,
        style_bold_applied: bool,
        struct_ops: usize,
    }

    impl MockProbeHost {
        fn new() -> Self {
            let wb = Workbook::new_blank();
            let doc = DocState::new_for_blank(&wb);
            Self {
                wb,
                undo: sheetcore::undo::UndoStack::default(),
                sheet_idx: 0,
                sel: (0, 0),
                sel_end: (0, 0),
                doc_gen: 0,
                status: String::new(),
                doc,
                probes: ProbeState {
                    _test_env: None,
                    reveal_probe_selection: false,
                    dump_once: false,
                    dump_accum: String::new(),
                    a11y_step: None,
                    async_save_fired: false,
                    key_seq: Vec::new(),
                    key_frames: 0,
                    type_seq: Vec::new(),
                    type_frames: 0,
                    cmd_seq: Vec::new(),
                    cmd_frames: 0,
                    macro_ran: false,
                    tabs_done: false,
                    paste_done: false,
                    probe_done: false,
                    style_done: false,
                    struct_done: false,
                    macro_done: false,
                    a_done: false,
                    b5_done: false,
                    b6_done: false,
                    c2_done: false,
                    b3_done: false,
                    b1_done: false,
                    d3_done: false,
                    b4_done: false,
                    probe_at: Instant::now(),
                    ribbon_probe_done: false,
                    frame_probe: None,
                    pending_autofit: None,
                    chart_auto: false,
                    shot_path: None,
                    shot_frames: 0,
                    shot_sent: false,
                },
                tb_sel: None,
                pic_sel: None,
                chart_sel: None,
                canvas_focus: CanvasFocus::Grid,
                pending_tab_switch: None,
                active_tab: 0,
                tab_count: 2,
                clip: None,
                invalid_gen: 0,
                invalid_cells: BTreeSet::new(),
                error_list: Vec::new(),
                switched_to: Vec::new(),
                opened_tabs: Vec::new(),
                style_bold_applied: false,
                struct_ops: 0,
            }
        }
    }

    impl HeadlessProbeHost for MockProbeHost {
        fn core_mut(&mut self) -> ProbeCore<'_> {
            ProbeCore {
                wb: &mut self.wb,
                undo: &mut self.undo,
                sheet_idx: &mut self.sheet_idx,
                sel: &mut self.sel,
                sel_end: &mut self.sel_end,
                doc_gen: &mut self.doc_gen,
                status: &mut self.status,
                has_net: false,
                has_open_rx: false,
                app_t0: Instant::now(),
            }
        }
        fn doc_mut(&mut self) -> &mut DocState { &mut self.doc }
        fn probes_mut(&mut self) -> &mut ProbeState { &mut self.probes }
        fn ensure_textbox_focus(&mut self) -> usize {
            if let Some(i) = self.canvas_focus.shape_primary() {
                i
            } else {
                self.set_canvas_focus(CanvasFocus::shape_single(0));
                0
            }
        }
        fn canvas_focus(&self) -> &CanvasFocus {
            &self.canvas_focus
        }
        fn set_canvas_focus(&mut self, focus: CanvasFocus) {
            self.tb_sel = focus.shape_primary();
            self.pic_sel = focus.picture();
            self.chart_sel = focus.chart();
            self.canvas_focus = focus;
        }
        fn workspace_tabs_mut(&mut self) -> (&mut Option<usize>, usize, usize) {
            (&mut self.pending_tab_switch, self.active_tab, self.tab_count)
        }
        fn tab_title(&self, idx: usize) -> String { format!("Tab{idx}") }
        fn set_cse_pending(&mut self, _pending: bool) {}
        fn clip_slot_mut(&mut self) -> &mut Option<Clip> { &mut self.clip }
        fn set_find_replace_terms(&mut self, _find: String, _replace: String) {}
        fn invalid_cache_mut(&mut self) -> (&mut u64, &BTreeSet<(u32, u32)>) {
            (&mut self.invalid_gen, &self.invalid_cells)
        }
        fn set_ribbon_tab(&mut self, _tab: usize) {}
        fn open_ribbon_dropdown(&mut self, _id: &str, _pos: egui::Pos2) -> bool { false }
        fn open_ribbon_menu(&mut self, _menu_id: &str, _pos: egui::Pos2, _sub_id: Option<&str>) -> bool { false }
        fn clone_spark_dlg(&self) -> Option<SparkDlg> { None }
        fn clear_spark_dlg(&mut self) {}
        fn set_unhide_open(&mut self, _open: bool) {}
        fn set_fmt_tab(&mut self, _tab: u8) {}
        fn set_rev_open(&mut self, _open: bool) {}
        fn set_xlink_dlg(&mut self, _open: bool) {}
        fn set_cf_mgr(&mut self, _open: bool) {}
        fn set_chart_mgr(&mut self, _open: bool) {}
        fn set_paste_special(&mut self, _open: bool) {}
        fn set_about_open(&mut self, _open: bool) {}
        fn set_members_open(&mut self, _open: bool) {}
        fn set_a11y_open(&mut self, _open: bool) {}
        fn a11y_issues(&self) -> &[sheetcore::a11y::Issue] { &[] }
        fn set_symbol_dlg(&mut self, _open: bool) {}
        fn set_ec_options(&mut self, _open: bool) {}
        fn error_list_mut(&mut self) -> &mut Vec<sheetcore::errors::Issue> { &mut self.error_list }
        fn configure_zh_preview(&mut self, _all_sheets: bool, _sheet: Option<usize>, _variant: Option<sheetcore::zhconv::Variant>) {}
        fn open_zh_preview_dlg(&mut self) -> (usize, sheetcore::zhconv::Variant) {
            (0, sheetcore::zhconv::Variant::Generic)
        }
        fn set_outline_set_dlg(&mut self, _open: bool) {}
        fn set_proof_only_sel(&mut self, _only_sel: bool) {}
        fn proof_issues(&self) -> &[sheetcore::proof::ProofIssue] { &[] }
        fn set_scen_dlg(&mut self, _open: bool) {}
        fn scen_msg(&self) -> &str { "" }
        fn set_print_job(&mut self, _printer: String, _copies: Option<u32>) {}
        fn macro_modules(&self) -> Option<&[sheetcore::vba_src::VbaModule]> { None }
        fn trace_precedents(&mut self) {}
        fn trace_dependents(&mut self) {}
        fn start_filter(&mut self) {}
        fn selected_filter_range(&self) -> Option<(u32, u32, u32, u32)> { None }
        fn spark_open_create(&mut self, _kind: sheetcore::sparkline::SparkKind) {}
        fn spark_commit(&mut self, _dlg: &SparkDlg) -> Result<usize, String> { Ok(0) }
        fn spark_open_edit(&mut self) {}
        fn tb_create(&mut self, _x: f32, _y: f32, _w: f32, _h: f32) {}
        fn tb_commit(&mut self, _idx: usize, _draft: sheetcore::textbox::TextBox) {}
        fn tb_open_edit(&mut self, _idx: usize) {}
        fn insert_picture_file(&mut self, _path: &Path) {}
        fn pic_commit(&mut self, _label: &str, _before: Vec<sheetcore::pic::Picture>) {}
        fn view_axes(&self) -> (Arc<sheetcore::layout::Axis>, Arc<sheetcore::layout::Axis>) {
            (
                Arc::new(sheetcore::layout::Axis::new(sheetcore::layout::DEFAULT_COL_W)),
                Arc::new(sheetcore::layout::Axis::new(sheetcore::layout::DEFAULT_ROW_H)),
            )
        }
        fn hide_current_sheet(&mut self) {}
        fn view_capture(&self, name: &str) -> ui_prefs::SavedView {
            ui_prefs::SavedView {
                name: name.to_string(),
                sheet_name: "Sheet1".into(),
                source_part: None,
                sheet_identity: None,
                zoom: 1.0,
                freeze: None,
                sel: (0, 0),
            }
        }
        fn views_key(&self) -> String { "mock".into() }
        fn view_apply(&mut self, _idx: usize) {}
        fn forecast_run(&mut self, _range: &str, _periods: u32) -> Result<String, String> { Ok(String::new()) }
        fn subtotal_run(&mut self, _range: &str, _key: &str, _value_cols: &str, _f: sheetcore::subtotal::SubFn) -> Result<String, String> { Ok(String::new()) }
        fn flashfill_run(&mut self, _range: &str, _src: &str, _dst: &str, _aux: &str) -> Result<String, String> { Ok(String::new()) }
        fn consolidate_run(&mut self, _sources: &str, _f: sheetcore::consolidate::ConsFn, _row_labels: bool, _col_labels: bool) -> Result<String, String> { Ok(String::new()) }
        fn open_format_dialog(&mut self) {}
        fn open_protect_sheet_dialog(&mut self) {}
        fn find_open_new_session(&mut self) {}
        fn open_dv_dialog(&mut self) {}
        fn reload_charts(&mut self) {}
        fn start_host(&mut self) {}
        fn a11y_scan(&mut self) {}
        fn open_error_check(&mut self) {}
        fn goal_seek_run(&mut self, _tr: u32, _tc: u32, _goal: f64, _vr: u32, _vc: u32) -> Result<f64, String> { Ok(0.0) }
        fn toggle_detail(&mut self, _hide: bool) {}
        fn zh_preview_scan(&mut self) {}
        fn set_outline_level(&mut self, _rows: bool, _level: u8) {}
        fn recalc_filter_hidden(&mut self) {}
        fn open_probe_filter_popup(&mut self, _range: (u32, u32, u32, u32), _col: u32, _anchor: egui::Pos2, _search: String, _ops_open: bool, _ops_anchor: egui::Pos2) {}
        fn open_proof(&mut self) {}
        fn proof_fix_cells(&mut self, _cells: Vec<(u32, u32)>) {}
        fn proof_apply_fix(&mut self, _only_sel: bool) {}
        fn zh_convert(&mut self, _to_trad: bool, _variant: sheetcore::zhconv::Variant) {}
        fn group_selection(&mut self) {}
        fn finish_sheet_change(&mut self) {}
        fn show_scenario(&mut self, _idx: usize) {}
        fn build_scenario_summary(&mut self, _results: &str) -> Result<String, String> { Ok(String::new()) }
        fn data_table_run(&mut self, _row_in: Option<(u32, u32)>, _col_in: Option<(u32, u32)>) -> Result<(String, usize), String> { Ok((String::new(), 0)) }
        fn revert_revision(&mut self, _idx: usize) {}
        fn apply_style_probe(&mut self, f: &dyn Fn(&mut sheetcore::style::CellStyle)) {
            let mut st = sheetcore::style::CellStyle::default();
            f(&mut st);
            self.style_bold_applied = st.bold;
        }
        fn current_style(&self) -> sheetcore::style::CellStyle { sheetcore::style::CellStyle::default() }
        fn copy_selection_by(&mut self, _dr: i64, _dc: i64) {}
        fn shift_insert_by(&mut self, _dr: i64, _dc: i64) {}
        fn move_selection_by(&mut self, _dr: i64, _dc: i64) {}
        fn print_to_printer(&mut self) {}
        fn export_pdf_to(&mut self, _path: &Path) {}
        fn release_lock(&mut self) {}
        fn begin_edit_for_lease_probe(&mut self) {}
        fn import_csv_from(&mut self, _path: &Path) {}
        fn finish_csv_probe(&mut self) {}
        fn refresh_import(&mut self) {}
        fn attach_query_tables(&mut self) {}
        fn commit_chart(&mut self, _ch: sheetcore::charts::Chart) {}
        fn make_table(&mut self) {}
        fn begin_edit_with(&mut self, _init: Option<String>) {}
        fn set_editing_buf(&mut self, _text: String) {}
        fn commit_edit(&mut self, _advance: Option<(i32, i32)>) {}
        fn compute_invalid(&mut self) {}
        fn clip_copy(&mut self, _cut: bool, _ctx: &egui::Context) {}
        fn clip_paste(&mut self, _values_only: bool, _text: Option<String>) {}
        fn replace_all(&mut self) {}
        fn add_sheet(&mut self) {}
        fn move_sheet(&mut self, _idx: usize, _delta: i32) {}
        fn delete_sheet(&mut self, _idx: usize) {}
        fn run_probe_sort(&mut self) {}
        fn run_dedup(&mut self) {}
        fn run_probe_split(&mut self) {}
        fn fill_to(&mut self, _target_row: u32, _vertical: bool) {}
        fn autofit_col(&mut self, _ctx: &egui::Context, _col: u32) {}
        fn open_macro_view(&mut self) {}
        fn structural(&mut self, _op: sheetcore::structural::Structural) {
            self.struct_ops += 1;
        }
        fn ribbon_action(&mut self, _action: &str, _ctx: &egui::Context) {}
        fn clear_selection(&mut self) {}
        fn do_undo(&mut self, _redo: bool) {}
        fn run_macro_via_excel(&mut self, _name: &str) {}
        fn switch_tab(&mut self, idx: usize) {
            self.active_tab = idx;
            self.switched_to.push(idx);
        }
        fn open_in_new_tab(&mut self, path: PathBuf) {
            self.opened_tabs.push(path);
        }
    }

    #[test]
    fn probe_stats_handles_empty_and_percentiles() {
        let mut empty = Vec::new();
        assert_eq!(probe_stats(&mut empty), (0, 0.0, 0.0, 0.0));

        let mut samples = vec![50.0, 10.0, 30.0, 20.0, 40.0];
        let (n, p50, p95, mx) = probe_stats(&mut samples);
        assert_eq!(n, 5);
        assert_eq!(p50, 30.0);
        assert_eq!(p95, 50.0);
        assert_eq!(mx, 50.0);
    }

    #[test]
    fn parse_helpers_handle_addrs_rects_and_pairs() {
        assert_eq!(parse_addr("$B$3"), Some((2, 1)));
        assert_eq!(parse_rect("A1:C4"), Some((0, 0, 3, 2)));
        assert_eq!(parse_rect("B2"), Some((1, 1, 1, 1)));
        assert_eq!(parse_u32_pair(" 4 , 7 "), Some((4, 7)));
        assert_eq!(parse_u32_pair("bad"), None);
    }

    #[test]
    fn post_load_hide_rows_cols_and_probes_work_via_narrow_host() {
        let env = TestEnv::new("headless_probes_narrow_host");
        env.sc("SC_HIDE_ROWS", "2,4");
        env.sc("SC_HIDE_COLS", "3");
        env.sc("SC_SHOW_FORMULAS", "1");
        env.sc("SC_STYLE_TEST", "1");
        env.sc("SC_STRUCT_TEST", "1");
        env.sc("SC_SWITCH_TAB", "1");

        let mut host = MockProbeHost::new();
        run_post_load_probes(&mut host);
        assert!(host.wb.sheet(0).hidden_rows_user.contains(&1));
        assert!(host.wb.sheet(0).hidden_rows_user.contains(&3));
        assert!(host.wb.sheet(0).hidden_cols.contains(&2));
        assert!(host.doc.view.show_formulas);
        assert!(host.doc_gen >= 2);

        style_probe(&mut host);
        assert!(host.probes.style_done);
        assert!(host.style_bold_applied);
        assert_eq!(host.sel, (1, 1));

        struct_probe(&mut host);
        assert!(host.probes.struct_done);
        assert_eq!(host.struct_ops, 1);

        tabs_probe(&mut host);
        assert!(host.probes.tabs_done);
        assert_eq!(host.switched_to, vec![1]);
    }
}
