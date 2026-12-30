use super::{SheetApp, egui};
use sheetcore::model::Workbook;
use sheetcore::pivot_parse::external::{ExternalPivot, SourceKind};
use std::{
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Operation {
    #[default]
    Refresh,
    Layout,
    Drill,
    Slicer,
    Timeline,
    Chart,
    Filter,
}
impl Operation {
    fn caption(self) -> &'static str {
        match self {
            Self::Refresh => "刷新透视表",
            Self::Layout => "调整字段位置",
            Self::Drill => "下钻所选数值",
            Self::Slicer => "创建切片器",
            Self::Timeline => "创建时间线",
            Self::Chart => "创建透视图",
            Self::Filter => "使用现有切片器或时间线",
        }
    }
    fn needs_field(self) -> bool {
        matches!(self, Self::Layout | Self::Slicer | Self::Timeline)
    }
}

pub(super) struct DesktopState {
    op: Operation,
    field: String,
    orientation: i32,
    pub(super) table: Option<(u64, String)>,
    pub(super) dismissed_table: Option<(u64, String)>,
    pending: Option<Receiver<Result<DesktopResult, String>>>,
    preview: Option<(u64, u64)>,
    control: String,
    members: Vec<String>,
    start: String,
    end: String,
}

impl Default for DesktopState {
    fn default() -> Self {
        Self {
            op: Operation::default(),
            field: String::new(),
            orientation: 0,
            table: None,
            dismissed_table: None,
            pending: None,
            preview: None,
            control: String::new(),
            members: Vec::new(),
            start: String::new(),
            end: String::new(),
        }
    }
}

impl DesktopState {
    pub(super) fn reset_on_doc_switch(&mut self) {
        self.table = None;
        self.dismissed_table = None;
    }
}

struct DesktopPanelOutput {
    run: bool,
    close_requested: bool,
}

struct DesktopResult {
    workbook: Workbook,
    origin: (u64, u64),
    sheet: String,
    cell: (u32, u32),
}

impl SheetApp {
    pub(crate) fn external_pivot_at(&self, cell: (u32, u32)) -> Option<&ExternalPivot> {
        let id = self.wb.sheets.get(self.sheet_idx)?.identity();
        self.wb
            .external_pivots
            .iter()
            .find(|p| p.contains(id, cell))
    }

    pub(crate) fn external_pivot_command(&mut self, action: &str) -> bool {
        let Some(ext) = self.external_pivot_at(self.sel).cloned() else {
            return false;
        };
        if action == "PivotFieldList" {
            use crate::app_state::{CloseReason, RightSidebarSlot};
            self.select_external_pivot();
            if self.is_non_ai_sidebar_open(RightSidebarSlot::PivotFields) {
                self.close_non_ai_sidebar(RightSidebarSlot::PivotFields, CloseReason::UserDismiss);
            } else {
                self.pivot_ui.desktop.op = Operation::Layout;
                self.open_non_ai_sidebar(RightSidebarSlot::PivotFields);
            }
            return true;
        }
        if action == "PivotDelete" {
            if self.edit_blocked() {
                return true;
            }
            if let Err(reason) = self.check_pivot_write(self.sheet_idx, ext.rect) {
                self.status = reason;
                return true;
            }
            let (r1, c1, r2, c2) = ext.rect;
            let si = self.sheet_idx;
            let was_shared_only = self.only_shared_cell_edits();
            // A guest's deletion can still be refused by the host, which takes it back without
            // looking at the history.
            let guest = self.net.as_ref().map_or(self.doc.collab.room_lost, |n| !n.hosting);
            let history = (!guest).then(|| sheetcore::undo::snapshot_sheet_in_place(&self.wb, si));
            let base_sheets: Vec<String> =
                self.wb.sheets.iter().map(|s| s.name.clone()).collect();
            let removed_before = self.wb.pivots_removed_parts.clone();
            let pivots_before = self.wb.pivots.clone();
            let mut before_cells = Vec::new();
            let mut unmerged_rects = Vec::new();
            {
                let sh = self.wb.sheet_mut(si);
                for m in sh.merges.iter() {
                    if m.0 <= r2 && m.2 >= r1 && m.1 <= c2 && m.3 >= c1 {
                        unmerged_rects.push(*m);
                    }
                }
                for r in r1..=r2 {
                    for c in c1..=c2 {
                        let cell = sh.get(r, c).map(|c| c.into_owned()).unwrap_or_default();
                        let style = sh.style_of(r, c);
                        if !cell.is_blank() || style != 0 {
                            before_cells.push((r, c, cell, style));
                        }
                        sh.remove(r, c);
                        sh.set_style(r, c, 0);
                    }
                }
                sh.unmerge_range(r1, c1, r2, c2);
            }
            self.wb
                .external_pivots
                .retain(|p| !(p.sheet_id == ext.sheet_id && p.part == ext.part));
            if !ext.part.is_empty() && !self.wb.pivots_removed_parts.contains(&ext.part) {
                self.wb.pivots_removed_parts.push(ext.part.clone());
            }
            self.pivot_ui.desktop.table = None;
            self.pivot_ui.desktop.dismissed_table = None;
            self.close_non_ai_sidebar(
                crate::app_state::RightSidebarSlot::PivotFields,
                crate::app_state::CloseReason::Preempted,
            );
            self.wb.dirty = true;
            self.doc_gen = self.doc_gen.wrapping_add(1);
            self.recalc_all_and_deps_adaptive();
            if self.net.is_some() || self.doc.collab.room_lost {
                let deltas: Vec<sheetcore::undo::CellDelta> = before_cells
                    .into_iter()
                    .map(|(row, col, before, before_style)| sheetcore::undo::CellDelta {
                        sheet: si,
                        row,
                        col,
                        before,
                        after: sheetcore::model::Cell::default(),
                        before_style,
                        after_style: 0,
                        dynamic: None,
                    })
                    .collect();
                let temp_edit = sheetcore::undo::PivotUndoEdit {
                    relocation: None,
                    target_sheet: si,
                    inserted_sheets: Vec::new(),
                    linked_charts: Vec::new(),
                    deltas,
                    col_widths: Vec::new(),
                    pivots_before,
                    pivots_after: self.wb.pivots.clone(),
                    removed_before,
                    removed_after: self.wb.pivots_removed_parts.clone(),
                };
                let patch = sheetcore::pivot_sync::PivotSyncPatch::from_undo_edit(
                    "删除外部数据透视表",
                    &temp_edit,
                    &self.wb,
                    true,
                );
                self.doc.collab.shift_intro.unrecorded_pivot = Some(Box::new(temp_edit));
                self.broadcast_pivot_sync(patch, base_sheets, was_shared_only);
                if self.pivot_edit_refused() {
                    self.wb.restore_external_pivot(si, ext, unmerged_rects);
                    return true;
                }
                for rect in unmerged_rects {
                    self.queue_or_broadcast_merge(si, rect, false);
                }
            }
            if let Some(before) = history {
                let after = before.capture_after(&self.wb);
                self.commit_structure_tx(
                    "删除外部数据透视表",
                    (si, self.sel.0, self.sel.1),
                    before,
                    after,
                    sheetcore::tx::TxEffects {
                        invalidate_render_caches: true,
                        touched_sheets: vec![si],
                        ..Default::default()
                    },
                );
            }
            self.status = format!("已删除外部数据透视表「{}」", ext.name);
            return true;
        }
        let op = match action {
            "PivotRefresh" => Operation::Refresh,
            "PivotDrillDown" => Operation::Drill,
            "PivotInsertSlicer" => Operation::Slicer,
            "PivotTimeline" => Operation::Timeline,
            "PivotChart" => Operation::Chart,
            _ => return false,
        };
        self.select_external_pivot();
        self.pivot_ui.desktop.dismissed_table = None;
        self.pivot_ui.desktop.op = op;
        self.open_non_ai_sidebar(crate::app_state::RightSidebarSlot::PivotFields);
        true
    }

    pub(super) fn select_external_pivot(&mut self) {
        use crate::app_state::{CloseReason, RightSidebarSlot};
        let Some(p) = self.external_pivot_at(self.sel) else {
            // 离开外部透视表区域时清空当前表键与关闭抑制，确保再次点入时侧边栏可靠恢复展开
            if self.pivot_ui.desktop.table.is_some() && self.active_pivot_index().is_none() {
                self.close_non_ai_sidebar(RightSidebarSlot::PivotFields, CloseReason::Preempted);
            }
            self.pivot_ui.desktop.table = None;
            self.pivot_ui.desktop.dismissed_table = None;
            return;
        };
        let key = (self.doc_uid, p.part.clone());
        let grid_focused = self.interaction.canvas_focus().is_grid();
        if self.pivot_ui.desktop.table.as_ref() != Some(&key) {
            let field = p
                .cache
                .fields
                .first()
                .map(|f| f.name.clone())
                .unwrap_or_default();
            let should_open =
                grid_focused && self.pivot_ui.desktop.dismissed_table.as_ref() != Some(&key);
            let state = &mut self.pivot_ui.desktop;
            if should_open {
                state.dismissed_table = None;
            }
            state.table = Some(key);
            state.op = Operation::Refresh;
            state.orientation = 1;
            state.field = field;
            state.control.clear();
            if should_open {
                self.open_non_ai_sidebar(RightSidebarSlot::PivotFields);
            }
        }
    }

    pub(crate) fn poll_external_pivot_pending(&mut self, ctx: &egui::Context) -> bool {
        if self.pivot_ui.desktop.pending.is_none()
            || crate::doc_io::tabs::foreground_input_pending(self)
        {
            return false;
        }
        let state = &mut self.pivot_ui.desktop;
        if let Some(rx) = &state.pending {
            match rx.try_recv() {
                Ok(result) => {
                    state.pending = None;
                    match result {
                        Ok(result) => {
                            self.accept_desktop_result(result);
                            return true;
                        }
                        Err(msg) => self.status = msg,
                    }
                }
                Err(mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(150))
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    state.pending = None;
                    self.status = "Excel 处理进程意外终止".into();
                }
            }
        }
        false
    }

    pub(super) fn draw_external_pivot(&mut self, ctx: &egui::Context) -> bool {
        use crate::app_state::{CloseReason, RightSidebarSlot};
        if self.poll_external_pivot_pending(ctx) {
            return true;
        }
        self.select_external_pivot();
        if !self.is_non_ai_sidebar_open(RightSidebarSlot::PivotFields) {
            return false;
        }
        let Some(p) = self.external_pivot_at(self.sel).cloned() else {
            return false;
        };
        let out = crate::ui_kit::side_panel_card("pivot_external_fields", 340.0, 260.0..=520.0)
            .with_header()
            .show(ctx, |ui, _inner_w| self.pivot_ui.desktop.show(ui, &p))
            .inner;
        if out.close_requested {
            self.close_non_ai_sidebar(RightSidebarSlot::PivotFields, CloseReason::UserDismiss);
        }
        if out.run {
            self.start_desktop_pivot(p);
        }
        true
    }

    fn accept_desktop_result(&mut self, result: DesktopResult) {
        let revision = (self.doc_uid, self.doc_gen);
        let reuse = self.pivot_ui.desktop.preview == Some(revision)
            && result.origin == revision
            && self.wb.path.is_none()
            && self.net.is_none()
            && self.tasks.saving.is_none()
            && self.workbook_draft_window(Some(self.doc_uid)).is_none();
        if reuse {
            self.cancel_bg_recalc_on_switch();
            self.reset_editor_state();
        } else if crate::doc_io::tabs::open_in_new_tab_after_check(self, PathBuf::new()).is_none() {
            return;
        }
        self.wb = result.workbook;
        self.workspace.wb_epoch = self.workspace.wb_epoch.wrapping_add(1);
        self.doc_gen = self.doc_gen.wrapping_add(1);
        self.sheet_idx = self
            .wb
            .sheets
            .iter()
            .position(|s| s.name == result.sheet)
            .unwrap_or(0);
        self.load_sheet_view(self.sheet_idx);
        self.sel = result.cell;
        self.on_workbook_loaded_audit();
        self.recalc_all_and_deps_adaptive();
        self.pivot_ui.desktop.preview = Some((self.doc_uid, self.doc_gen));
        self.status = "已应用 Excel 透视操作。可继续操作，或另存为工作簿。".into();
    }

    fn start_desktop_pivot(&mut self, p: ExternalPivot) {
        let wb = self.wb.clone();
        let origin = (self.doc_uid, self.doc_gen);
        let state = &mut self.pivot_ui.desktop;
        let args = DesktopRequest {
            sheet: self.wb.sheets[self.sheet_idx].name.clone(),
            table: p.name,
            field: state.field.clone(),
            op: state.op,
            orientation: state.orientation,
            cell: self.sel,
            control: state.control.clone(),
            members: state.members.clone(),
            start: state.start.clone(),
            end: state.end.clone(),
        };
        let (tx, rx) = mpsc::channel();
        state.pending = Some(rx);
        crate::bg_gate::spawn_named("cellan-pivot-desktop", move || {
            let outcome =
                sheetcore::pivot_parse::external::desktop_snapshot(&wb, |src, stage, password| {
                    args.run(src, stage, password)
                })
                .map(|workbook| {
                    let mut sheet = args.sheet;
                    let mut cell = args.cell;
                    if args.op == Operation::Drill
                        && let Some(detail) = workbook
                            .sheets
                            .iter()
                            .find(|s| !wb.sheets.iter().any(|original| original.name == s.name))
                    {
                        sheet = detail.name.clone();
                        cell = (0, 0);
                    } else if let Some(current) = workbook
                        .external_pivots
                        .iter()
                        .find(|p| p.name == args.table)
                    {
                        cell = (
                            cell.0.clamp(current.rect.0, current.rect.2),
                            cell.1.clamp(current.rect.1, current.rect.3),
                        );
                    }
                    DesktopResult {
                        workbook,
                        origin,
                        sheet,
                        cell,
                    }
                })
                .map_err(|e| format!("Excel 未生成透视结果。{e:#}"));
            let _ = tx.send(outcome);
        });
    }
}

struct DesktopRequest {
    sheet: String,
    table: String,
    field: String,
    op: Operation,
    orientation: i32,
    cell: (u32, u32),
    control: String,
    members: Vec<String>,
    start: String,
    end: String,
}
impl DesktopRequest {
    fn run(&self, src: &Path, stage: &Path, password: Option<&str>) -> anyhow::Result<()> {
        use std::io::{Read, Write};
        use std::process::Stdio;
        let program = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
            .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
        let mut cmd = crate::hidden_console_cmd(
            program
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("PowerShell 路径无法读取"))?,
        );
        let script = concat!(
            include_str!("../../core/src/office_instance.ps1"),
            "\n",
            include_str!("pivot_native.ps1")
        );
        cmd.args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            script,
        ])
        .env("CELLAN_PIVOT_SOURCE", src)
        .env("CELLAN_PIVOT_RESULT", stage)
        .env("CELLAN_PIVOT_SHEET", &self.sheet)
        .env("CELLAN_PIVOT_TABLE", &self.table)
        .env("CELLAN_PIVOT_FIELD", &self.field)
        .env("CELLAN_PIVOT_OPERATION", format!("{:?}", self.op))
        .env("CELLAN_PIVOT_ORIENTATION", self.orientation.to_string())
        .env("CELLAN_PIVOT_ROW", (self.cell.0 + 1).to_string())
        .env("CELLAN_PIVOT_COL", (self.cell.1 + 1).to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
        let mut child = cmd.spawn()?;
        if let Some(mut input) = child.stdin.take() {
            let data = serde_json::json!({"password":password.unwrap_or(""),"control":self.control,"members":self.members,
                "start":self.start,"end":self.end});
            input.write_all(serde_json::to_string(&data)?.as_bytes())?;
        }
        let deadline = Instant::now() + Duration::from_secs(180);
        loop {
            if let Some(status) = child.try_wait()? {
                if status.success() {
                    return Ok(());
                }
                let mut diagnostic = String::new();
                if let Some(output) = child.stdout.take() {
                    let _ = output.take(512).read_to_string(&mut diagnostic);
                }
                anyhow::bail!(
                    "请检查本机 Excel、数据源权限和字段类型。{}",
                    diagnostic.trim()
                );
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                anyhow::bail!("Excel 或数据源响应超时（180 秒）")
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    #[test]
    fn insert_slicer_ribbon_targets_the_selected_external_report() {
        let _env = crate::test_env::TestEnv::new("external-pivot-ribbon-slicer");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;
        app.workspace.show_start = false;
        let part = "xl/pivotTables/pivotTable9.xml";
        let id = app.wb.sheets[0].identity();
        app.wb.external_pivots.push(ExternalPivot::stub_for_test(
            id, "Olap".into(), part.into(), (0, 0, 4, 1),
        ));
        app.sel = (2, 1);
        assert!(app.ctl_state("InsertSlicer").enabled);
        app.ribbon_action("InsertSlicer", &ctx);
        assert_eq!(app.pivot_ui.desktop.table, Some((app.doc_uid, part.into())));
        assert_eq!(app.pivot_ui.desktop.op, Operation::Slicer);
        assert!(app.is_non_ai_sidebar_open(crate::app_state::RightSidebarSlot::PivotFields));
        assert!(app.pivot_ui.slicer_picker_pivot_id.is_none());
        assert!(app.pivot_ui.desktop.pending.is_none());
    }

    #[test]
    fn desktop_pivot_reuses_an_untouched_preview_and_preserves_a_newer_draft() {
        let _env = crate::test_env::TestEnv::new("external-pivot-result-tabs");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.workspace.has_open_workbook = true;
        app.workspace.show_start = false;
        let prepare = |app: &SheetApp| DesktopResult {
            workbook: Workbook::new_blank(),
            origin: (app.doc_uid, app.doc_gen),
            sheet: app.wb.sheets[0].name.clone(),
            cell: (0, 0),
        };
        let original = app.doc_uid;
        app.accept_desktop_result(prepare(&app));
        let preview = app.doc_uid;
        assert_ne!(preview, original);
        assert_eq!(app.workspace.tabs.len(), 2);
        app.accept_desktop_result(prepare(&app));
        assert_eq!((app.doc_uid, app.workspace.tabs.len()), (preview, 2));
        let pending = prepare(&app);
        app.wb.sheets[0].set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::text("concurrent draft"),
                formula: None,
            },
        );
        app.doc_gen = app.doc_gen.wrapping_add(1);
        app.accept_desktop_result(pending);
        assert_eq!(app.workspace.tabs.len(), 3);
        app.switch_tab(1);
        assert_eq!(app.wb.sheets[0].value(0, 0).display(), "concurrent draft");
    }

    #[test]
    #[ignore = "requires Microsoft desktop Excel, ACE, and the companion external source fixture"]
    fn native_flat_slicer_applies_shared_item_selection_and_reopens_it() {
        let _env = crate::test_env::TestEnv::new("external-pivot-native-flat-slicer");
        let model = PathBuf::from(
            std::env::var_os("CELLAN_TEST_EXTERNAL_PIVOT").expect("generate native fixture"),
        );
        let path = model.with_file_name(format!(
            "{}-ole.xlsx",
            model.file_stem().unwrap().to_string_lossy()
        ));
        let wb = sheetcore::xlsx::load(&path).unwrap();
        let pivot = &wb.external_pivots[0];
        assert_eq!(pivot.cache.kind, SourceKind::Relational);
        let slicer = pivot.controls.iter().find(|c| !c.timeline).unwrap();
        let east = slicer
            .members
            .iter()
            .find(|(_, c)| c == "East")
            .unwrap()
            .0
            .clone();
        let before = wb.sheets[0].value(3, 1);
        assert_ne!(before, wb.sheets[0].value(5, 1));
        let req = DesktopRequest {
            sheet: "Report".into(),
            table: pivot.name.clone(),
            field: "Group".into(),
            op: Operation::Filter,
            orientation: 0,
            cell: (3, 1),
            control: slicer.name.clone(),
            members: vec![east.clone()],
            start: String::new(),
            end: String::new(),
        };
        let result = sheetcore::pivot_parse::external::desktop_snapshot(&wb, |src, out, pw| {
            req.run(src, out, pw)
        })
        .unwrap();
        let after = &result.external_pivots[0];
        assert_eq!(after.controls[0].selected, vec![east]);
        assert_eq!(result.sheets[0].value(3, 1), before);
        assert_eq!(result.sheets[0].value(4, 1), before);
    }

    // Native acceptance fixture is generated locally by scripts/excel_external_model_fixture.ps1.
    #[test]
    #[ignore = "requires Microsoft desktop Excel and the generated disposable embedded model"]
    fn native_model_snapshot_calls_excel_and_returns_editable_results() {
        let _env = crate::test_env::TestEnv::new("external-pivot-native-model");
        let path = PathBuf::from(
            std::env::var_os("CELLAN_TEST_EXTERNAL_PIVOT")
                .expect("set CELLAN_TEST_EXTERNAL_PIVOT to generated fixture"),
        );
        let mut wb = sheetcore::xlsx::load(&path).unwrap();
        let sheet = wb.sheets.iter().position(|s| s.name == "Data").unwrap();
        wb.sheets[sheet].set(
            1,
            1,
            sheetcore::Cell {
                value: sheetcore::Value::Number(17.0),
                formula: None,
            },
        );
        let measure = wb.external_pivots[0]
            .cache
            .fields
            .iter()
            .find(|f| f.measure && f.name.contains("Amount"))
            .unwrap()
            .name
            .clone();
        let report = wb.sheets.iter().position(|s| s.name == "Report").unwrap();
        for (i, args) in [
            "".to_owned(),
            r#","[Sales].[Group].[Group]","[Sales].[Group].&[East]""#.to_owned(),
            r#","Group","West""#.to_owned(),
        ]
        .into_iter()
        .enumerate()
        {
            let f = format!(r#"=GETPIVOTDATA("{measure}",$A$3{args})"#);
            wb.sheets[report].set(
                i as u32,
                8,
                sheetcore::Cell {
                    formula: Some(f.into()),
                    value: sheetcore::Value::Empty,
                },
            );
        }
        let assert_formula = |wb: &Workbook, expected: [&str; 3]| {
            let mut current = wb.clone();
            sheetcore::formula::recalc_all(&mut current);
            let sheet = current.sheets.iter().find(|s| s.name == "Report").unwrap();
            for (r, text) in expected.into_iter().enumerate() {
                assert_eq!(sheet.value(r as u32, 8).display(), text)
            }
        };
        wb.dirty = true;
        let run = |wb: &Workbook,
                   op: Operation,
                   field: &str,
                   control: &str,
                   members: Vec<String>,
                   period: (&str, &str)| {
            let args = DesktopRequest {
                sheet: "Report".into(),
                table: "SalesPivot".into(),
                field: field.into(),
                op,
                orientation: 2,
                cell: (3, 1),
                control: control.into(),
                members,
                start: period.0.into(),
                end: period.1.into(),
            };
            sheetcore::pivot_parse::external::desktop_snapshot(wb, |src, out, pw| {
                args.run(src, out, pw)
            })
            .unwrap_or_else(|e| panic!("{op:?}: {e:#}"))
        };
        let result = run(&wb, Operation::Refresh, "", "", vec![], ("", ""));
        assert_formula(&result, ["67", "37", "30"]);
        let report = result.sheets.iter().find(|s| s.name == "Report").unwrap();
        assert_eq!(report.value(3, 1), sheetcore::Value::Number(37.0)); // changed the worksheet input in memory
        let drilled = run(&result, Operation::Drill, "", "", vec![], ("", ""));
        assert_eq!(drilled.sheets.len(), result.sheets.len() + 1);
        let layout = run(
            &result,
            Operation::Layout,
            "[Sales].[Group]",
            "",
            vec![],
            ("", ""),
        );
        let report = layout.sheets.iter().find(|s| s.name == "Report").unwrap();
        assert_eq!(report.value(3, 1).display(), "East");
        let slicer = run(
            &result,
            Operation::Slicer,
            "[Sales].[Group]",
            "",
            vec![],
            ("", ""),
        );
        let c = slicer.external_pivots[0]
            .controls
            .iter()
            .find(|c| !c.timeline)
            .unwrap();
        let member = c
            .members
            .iter()
            .find(|(_, caption)| caption == "East")
            .unwrap()
            .0
            .clone();
        let filtered = run(
            &slicer,
            Operation::Filter,
            "",
            &c.name,
            vec![member],
            ("", ""),
        );
        assert_formula(&filtered, ["37", "37", "#REF!"]);
        let r = filtered.sheets.iter().find(|s| s.name == "Report").unwrap();
        assert_eq!(r.value(4, 1), sheetcore::Value::Number(37.0));
        let timeline = run(
            &result,
            Operation::Timeline,
            "[Sales].[Date]",
            "",
            vec![],
            ("", ""),
        );
        let t = timeline.external_pivots[0]
            .controls
            .iter()
            .find(|c| c.timeline)
            .unwrap();
        let dated = run(
            &timeline,
            Operation::Filter,
            "",
            &t.name,
            vec![],
            ("2024-01-01", "2024-01-31"),
        );
        let r = dated.sheets.iter().find(|s| s.name == "Report").unwrap();
        assert_eq!(r.value(4, 1), sheetcore::Value::Number(37.0));
        let chart = run(&result, Operation::Chart, "", "", vec![], ("", ""));
        assert!(
            chart
                .sheets
                .iter()
                .flat_map(|s| s.charts.iter())
                .any(|c| !c.pivot_source.is_empty())
        );
        assert_eq!(
            sheetcore::xlsx::load(&path).unwrap().sheets[sheet].value(1, 1),
            sheetcore::Value::Number(10.0)
        );
    }
}
impl DesktopState {
    fn show(&mut self, ui: &mut egui::Ui, pivot: &ExternalPivot) -> DesktopPanelOutput {
        let pal = crate::theme::palette();
        let mut close_requested = false;
        ui.spacing_mut().item_spacing.y = 0.0;
        crate::ui_kit::side_panel_header(
            ui,
            crate::ui_icons::Icon::Pivot,
            pal.accent_tint,
            pal.accent_border(),
            pal.brand_ink(),
            crate::i18n::pick("数据透视表字段", "PivotTable Fields"),
            None,
            |ui| {
                close_requested = crate::ui_kit::close_icon_button(
                    ui, crate::i18n::pick("关闭字段列表", "Close Field List"),
                ).clicked();
            },
        );

        let mut run = false;
        egui::Frame::NONE
            .inner_margin(egui::Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                crate::ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        egui::RichText::new(&pivot.name)
                            .font(crate::ui_kit::medium_in(ui.ctx(), crate::ui_kit::T_BODY))
                            .color(pal.text),
                    );
                    ui.label(
                        egui::RichText::new(match pivot.cache.kind {
                            SourceKind::WorkbookModel => "工作簿数据模型",
                            SourceKind::Olap => "外部 OLAP 多维数据集",
                            SourceKind::Relational => "外部数据连接",
                            SourceKind::LinkedWorkbook => "外部工作簿数据源",
                        })
                        .size(crate::ui_kit::T_SMALL)
                        .color(pal.text_weak),
                    );
                    if !pivot.cache.connection_name.is_empty() {
                        ui.label(
                            egui::RichText::new(&pivot.cache.connection_name)
                                .size(crate::ui_kit::T_SMALL)
                                .color(pal.text_muted),
                        );
                    }
                });

                crate::ui_kit::dialog_section_title(ui, "字段列表");
                crate::ui_kit::dialog_list_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let base_widgets = ui.visuals().widgets.clone();
                    crate::ui_kit::style_list_scrollbar(ui);
                    egui::ScrollArea::vertical()
                        .id_salt("external_fields")
                        .max_height(230.0)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            ui.visuals_mut().widgets = base_widgets;
                            for field in &pivot.cache.fields {
                                let caption = if field.measure {
                                    format!("Σ  {}", field.caption)
                                } else {
                                    field.caption.clone()
                                };
                                if crate::ui_kit::selectable_item(ui, self.field == field.name, caption)
                                    .on_hover_text(&field.name)
                                    .clicked()
                                {
                                    self.field.clone_from(&field.name);
                                }
                            }
                        });
                });

                crate::ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    crate::ui_kit::dialog_section_title(ui, "操作设置");
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("操作")
                                .size(crate::ui_kit::T_SMALL)
                                .color(pal.text_weak),
                        );
                        let mut picked_op: Option<Operation> = None;
                        crate::ui_kit::combo_box_custom(
                            ui,
                            "pivot_desktop_op",
                            self.op.caption(),
                            200.0,
                            |ui, close| {
                                for op in [
                                    Operation::Refresh,
                                    Operation::Layout,
                                    Operation::Drill,
                                    Operation::Slicer,
                                    Operation::Timeline,
                                    Operation::Chart,
                                ] {
                                    if crate::ui_kit::combo_option_row(
                                        ui,
                                        op.caption(),
                                        self.op == op,
                                        188.0,
                                    )
                                    .clicked()
                                    {
                                        picked_op = Some(op);
                                        *close = true;
                                    }
                                }
                                if !pivot.controls.is_empty()
                                    && crate::ui_kit::combo_option_row(
                                        ui,
                                        Operation::Filter.caption(),
                                        self.op == Operation::Filter,
                                        188.0,
                                    )
                                    .clicked()
                                {
                                    picked_op = Some(Operation::Filter);
                                    *close = true;
                                }
                            },
                        );
                        if let Some(op) = picked_op {
                            self.op = op;
                        }
                    });
                    if self.op == Operation::Filter {
                        self.show_filter(ui, pivot);
                    }
                    if self.op == Operation::Layout {
                        let labels: [(i32, &str); 5] = [
                            (0, "移出报表"),
                            (1, "行"),
                            (2, "列"),
                            (3, "筛选器"),
                            (4, "值"),
                        ];
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new("字段位置")
                                    .size(crate::ui_kit::T_SMALL)
                                    .color(pal.text_weak),
                            );
                            crate::ui_kit::combo_box(
                                ui,
                                "pivot_desktop_orientation",
                                &mut self.orientation,
                                &labels,
                                148.0,
                            );
                        });
                    }
                    if self.op.needs_field() && !self.field.is_empty() {
                        ui.label(
                            egui::RichText::new(&self.field)
                                .size(crate::ui_kit::T_SMALL)
                                .color(pal.accent),
                        );
                    }
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new("字段与数值来自工作簿缓存。执行后允许本机 Excel 访问此工作簿的数据源。当前编辑将随快照送入 Excel，结果在 CELLAN 透视副本中打开。")
                            .size(crate::ui_kit::T_SMALL)
                            .color(pal.text_weak),
                    );
                    if self.pending.is_some() {
                        ui.spinner();
                    }
                });

                let enabled = self.pending.is_none() && (!self.op.needs_field() || !self.field.is_empty());
                run = ui
                    .add_enabled_ui(enabled, |ui| {
                        crate::ui_kit::primary_button(ui, "允许访问数据源并应用到透视副本").clicked()
                    })
                    .inner;
            });
        DesktopPanelOutput {
            run,
            close_requested,
        }
    }

    fn show_filter(&mut self, ui: &mut egui::Ui, pivot: &ExternalPivot) {
        let pal = crate::theme::palette();
        for control in &pivot.controls {
            if crate::ui_kit::selectable_item(ui, self.control == control.name, &control.name)
                .clicked()
                || self.control.is_empty()
            {
                self.control = control.name.clone();
                self.members = control
                    .selected
                    .iter()
                    .filter(|id| control.members.iter().any(|(member, _)| member == *id))
                    .cloned()
                    .collect();
                let dates = control.range.clone().unwrap_or_default();
                self.start = dates.0.chars().take(10).collect();
                self.end = dates.1.chars().take(10).collect();
            }
        }
        let Some(control) = pivot.controls.iter().find(|c| c.name == self.control) else {
            return;
        };
        if control.timeline {
            ui.label(
                egui::RichText::new("起止日期（YYYY-MM-DD），清空可取消筛选")
                    .size(crate::ui_kit::T_SMALL)
                    .color(pal.text_weak),
            );
            let w = ui.available_width();
            let _ = crate::ui_kit::singleline_input(ui, &mut self.start, w, "YYYY-MM-DD");
            let _ = crate::ui_kit::singleline_input(ui, &mut self.end, w, "YYYY-MM-DD");
        } else {
            crate::ui_kit::dialog_list_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                let base_widgets = ui.visuals().widgets.clone();
                crate::ui_kit::style_list_scrollbar(ui);
                egui::ScrollArea::vertical()
                    .id_salt("external_members")
                    .max_height(180.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.visuals_mut().widgets = base_widgets;
                        for (member, caption) in &control.members {
                            let mut chosen = self.members.contains(member);
                            if ui.checkbox(&mut chosen, caption).changed() {
                                if chosen {
                                    self.members.push(member.clone());
                                } else {
                                    self.members.retain(|v| v != member);
                                }
                            }
                        }
                    });
            });
            ui.add_space(4.0);
            if crate::ui_kit::compact_button(ui, "清除筛选").clicked() {
                self.members.clear();
            }
        }
    }
}

#[cfg(test)]
#[test]
fn returned_pivot_snapshot_waits_for_validation_and_opens_in_its_own_tab() {
    use sheetcore::{
        Cell, Value,
        dv::{DataValidation, DvKind, DvStyle},
        xlsx,
    };
    let env = crate::test_env::TestEnv::new("snapshot-validate-tab");
    env.sc("SC_AUTO_SHARE", "0");
    for mode in [
        "valid",
        "valid-saving",
        "stop",
        "info",
        "warn",
        "warn-tab",
        "cancel-tab",
    ] {
        let ctx = egui::Context::default();
        let mut a = SheetApp::new_with_context(&ctx, None);
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.app.autosave = false;
        a.app.prefs.autorecover = false;
        a.app.prefs.backup_enabled = false;
        a.app.prefs.local_history = false;
        a.doc.collab.auto_share = false;
        let mut src = Workbook::new_blank();
        src.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Number(100.),
                formula: None,
            },
        );
        let file = env.path(&format!("pivot-{mode}.xlsx"));
        xlsx::save_atomic(&file, &src).unwrap();
        a.wb = xlsx::load(&file).unwrap();
        let origin = (a.doc_uid, a.doc_gen);
        let copied =
            sheetcore::pivot_parse::external::desktop_snapshot(&a.wb, |input, output, _| {
                std::fs::copy(input, output)?;
                Ok(())
            })
            .unwrap();
        assert!(copied.dirty && copied.path.is_none());
        let result = DesktopResult {
            origin,
            workbook: copied,
            sheet: a.wb.sheet(0).name.clone(),
            cell: (6, 2),
        };
        let (tx, rx) = mpsc::channel();
        a.pivot_ui.desktop.pending = Some(rx);
        if mode.ends_with("-tab") {
            a.open_in_new_tab(PathBuf::new());
        }
        let owner = a.doc_uid;
        let tab = a.workspace.active_tab;
        let count = a.workspace.tabs.len();
        assert_eq!(owner != origin.0, mode.ends_with("-tab"));
        let style = match mode {
            "stop" => DvStyle::Stop,
            "info" => DvStyle::Information,
            _ => DvStyle::Warning,
        };
        a.wb.sheet_mut(0).dv.push(DataValidation {
            ranges: vec![(1, 1, 1, 1)],
            kind: DvKind::Whole,
            f1: "1".into(),
            f2: "10".into(),
            error_style: style,
            show_error: true,
            ..Default::default()
        });
        a.sel = (9, 11);
        a.sel_end = a.sel;
        a.begin_edit(Some("451".into()));
        assert!(a.commit_edit(None));
        a.sel = (1, 1);
        a.sel_end = a.sel;
        let valid = mode.starts_with("valid");
        a.begin_edit(Some(if valid { "8" } else { "99" }.into()));
        assert_eq!(a.commit_edit(None), valid);
        if mode == "valid-saving" {
            a.save(false);
            assert!(a.has_pending_save());
        }
        assert!(tx.send(Ok(result)).is_ok());
        if !valid {
            for _ in 0..2 {
                assert!(!a.poll_external_pivot_pending(&ctx));
                assert_eq!((a.doc_uid, a.workspace.tabs.len()), (owner, count));
                assert_eq!(a.wb.sheet(0).value(9, 11), Value::Number(451.));
                assert_eq!(a.wb.sheet(0).value(1, 1), Value::Empty);
                assert_eq!(a.undo.depth(), (1, 0));
            }
            if mode == "stop" {
                assert_eq!(a.editing.as_ref().unwrap().buf, "99");
                a.cancel_edit();
            } else {
                assert_eq!(a.editor.dv_alert.as_ref().unwrap().buf, "99");
                a.resolve_dv_alert(if mode == "cancel-tab" {
                    crate::DvAlertChoice::Cancel
                } else {
                    crate::DvAlertChoice::Primary
                });
            }
        }
        let start = Instant::now();
        while a.workspace.tabs.len() == count {
            let _ = a.poll_external_pivot_pending(&ctx);
            a.poll_save();
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "{mode}: {}",
                a.status
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(a.workspace.tabs.len(), count + 1);
        assert!(![owner, origin.0].contains(&a.doc_uid));
        assert!(a.wb.path.is_none() && a.wb.dirty);
        assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number(100.));
        assert_eq!(a.wb.sheet(0).value(1, 1), Value::Empty);
        assert_eq!(a.wb.sheet(0).value(9, 11), Value::Empty);
        assert!(!a.poll_external_pivot_pending(&ctx));
        a.switch_tab(tab);
        assert_eq!(a.doc_uid, owner);
        let expected = if valid {
            Value::Number(8.)
        } else if matches!(mode, "cancel-tab" | "stop") {
            Value::Empty
        } else {
            Value::Number(99.)
        };
        assert_eq!(a.wb.sheet(0).value(9, 11), Value::Number(451.));
        assert_eq!(a.wb.sheet(0).value(1, 1), expected);
        assert_eq!(
            a.undo.depth(),
            (if expected == Value::Empty { 1 } else { 2 }, 0)
        );
        if mode == "valid-saving" {
            while a.has_pending_save() {
                a.poll_save();
                assert!(start.elapsed() < Duration::from_secs(10));
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(
                xlsx::load(&file).unwrap().sheet(0).value(9, 11),
                Value::Number(451.)
            );
        }
    }
}
