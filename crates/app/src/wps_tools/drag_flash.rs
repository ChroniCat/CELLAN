//! Shift the fill handle's last vertical drag to Flash Fill in one transaction.
//! Inference reads the state before the drag. The live sheet keeps the drag
//! result until the complete replacement has passed ordinary fill preflight.

use super::{FillMode, LastFillState};
use sheetcore::flashfill::FlashFillPlan;
use sheetcore::{Sheet, Workbook};
use std::collections::HashSet;
use std::sync::Arc;

#[derive(Clone)]
pub(crate) struct DragFlashGuard {
    pub(crate) original: Arc<Sheet>,
    pub(super) stamp: DragStamp,
}

#[derive(Clone, PartialEq)]
pub(super) struct DragStamp {
    doc_uid: u64,
    doc_gen: u64,
    sheet_id: u64,
    cells: sheetcore::store::CellVersion,
    coordinates: u64,
    styles: u64,
    merges: u64,
    filter: u64,
    hidden: u64,
}

pub(super) fn supports(sh: &Sheet, rect: (u32, u32, u32, u32), keys: &[(u32, u32)]) -> bool {
    let (top, col, bottom, _) = rect;
    // A spill tail has no authored input in the ordinary fill history. Never
    // reinterpret that omission as permission to write an inferred literal.
    !sh.any_merge_overlapping_rect(top, col, bottom, col)
        && !sh
            .arrays
            .iter()
            .any(|&(_, (r1, c1, r2, c2))| c1 <= col && col <= c2 && r1 <= bottom && top <= r2)
        && (sh.spilled.is_empty()
            || !keys
                .iter()
                .any(|&(r, c)| sh.input_state(r, c).is_spill_tail()))
}

impl DragStamp {
    pub(super) fn capture(sh: &Sheet, doc_uid: u64, doc_gen: u64) -> Self {
        Self {
            doc_uid,
            doc_gen,
            sheet_id: sh.identity,
            cells: sh.cell_version().clone(),
            coordinates: sh.coordinate_revision(),
            styles: sh.display_style_revision(),
            merges: sh.merges_revision(),
            filter: sh.hidden_rows.revision(),
            hidden: sh.hidden_rows_user.revision(),
        }
    }
}

pub(super) struct DragRequest {
    pub snapshot: Workbook,
    pub rect: (u32, u32, u32, u32),
    pub anchor: (u32, u32),
    pub examples: Vec<u32>,
    pub allowed: HashSet<u32>,
}

pub(super) fn prepare(wb: &Workbook, last: &LastFillState) -> Result<DragRequest, String> {
    let (top, col, bottom, _) = last.src_rect;
    let rect = (
        top.min(last.fill_rect.0),
        col,
        bottom.max(last.fill_rect.2),
        col,
    );
    let sh = &last
        .flash_guard
        .as_ref()
        .ok_or("请重新拖动填充柄")?
        .original;
    let examples: Vec<_> = sh
        .iter_rect_views(last.src_rect)
        .map(|(key, _)| key.row)
        .filter(|r| !sh.hidden_rows.contains(r) && !sh.hidden_rows_user.contains(r))
        .filter(|&r| sh.input_state(r, col).is_literal())
        .collect();
    let anchor = (
        *examples
            .first()
            .ok_or("请先输入一个可见示例，再拖动填充柄")?,
        col,
    );
    let allowed: HashSet<_> = last
        .before
        .iter()
        .filter(|(r, _, input, _)| input.is_none() && !sh.hidden_rows_user.contains(r))
        .map(|entry| entry.0)
        .collect();
    if allowed.is_empty() {
        return Err("拖动前没有可智能填充的可见空白格，已保留当前结果".into());
    }
    let mut snapshot = Workbook::default();
    snapshot.sheets.push(sh.as_ref().clone());
    snapshot.styles = wb.styles.clone();
    snapshot.date_system = wb.date_system;
    Ok(DragRequest {
        snapshot,
        rect,
        anchor,
        examples,
        allowed,
    })
}

pub(super) fn stage(
    wb: &Workbook,
    last: &LastFillState,
    plan: &FlashFillPlan,
) -> Result<(LastFillState, sheetcore::style::StyleTable), String> {
    if plan.writes.is_empty() {
        return Err("未找到可匹配的空白格，已保留拖动填充结果".into());
    }
    let sh = wb.sheet(last.sheet_idx);
    let mut staged = last.clone();
    let mut styles = wb.styles.clone();
    // The destination snapshot is captured by rect_keys in ascending row
    // order, including for upward drags. Any out-of-scope result rejects
    // the whole plan. Existing inputs and unrecognized rows stay original.
    for write in &plan.writes {
        let index = staged
            .before
            .binary_search_by_key(&write.row, |entry| entry.0)
            .map_err(|_| "智能填充范围已改变，请重新拖动填充柄")?;
        let (row, col, input, sid) = &mut staged.before[index];
        if write.col != *col
            || plan.dst_col != *col
            || input.is_some()
            || sh.hidden_rows.contains(row)
            || sh.hidden_rows_user.contains(row)
        {
            return Err("智能填充目标不再可用，已保留拖动填充结果".into());
        }
        *input = Some(write.cell.clone());
        if let Some(format) = &write.auto_format {
            *sid = crate::flash_fill::derived_format(&mut styles, *sid, format)?;
        }
    }
    if !staged.before_runs.has_runs()
        && staged.before_dv.as_deref() == Some(&sh.dv)
        && staged.before.iter().all(|(r, c, input, sid)| {
            if sh.style_of(*r, *c) != *sid || sh.rich.contains_key(&(*r, *c)) {
                return false;
            }
            let state = sh.input_state(*r, *c);
            match (state.input.as_deref(), input) {
                (None, None) => state.is_empty(),
                (Some(cur), Some(dest)) => {
                    cur.same_input(dest)
                        && state.declared_dynamic
                            == staged
                                .before_declarations
                                .contains(&sheetcore::model::CellRef::new(*r, *c))
                }
                _ => false,
            }
        })
    {
        return Err("智能填充与当前结果相同，无需更改".into());
    }
    staged.mode = FillMode::FlashFill;
    Ok((staged, styles))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SheetApp, test_env::TestEnv};
    use eframe::egui;
    use sheetcore::{
        Cell, Value,
        dv::{DataValidation, DvKind},
    };

    fn text(s: &str) -> Cell {
        Cell {
            value: Value::Text(s.into()),
            formula: None,
        }
    }

    fn fixture(ctx: &egui::Context) -> Box<SheetApp> {
        let mut app = SheetApp::new_with_context(ctx, None);
        app.workspace.show_start = false;
        app.app.prefs.name_onboarded = true;
        app.sel = (0, 1);
        app.sel_end = app.sel;
        app.wb.sheet_mut(0).set(0, 1, text("研发"));
        app
    }

    fn click_flash(app: &mut SheetApp, ctx: &egui::Context) {
        ctx.enable_accesskit();
        app.editor.last_fill.as_mut().unwrap().popup_open = true;
        let frame = |app: &mut SheetApp, events| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                events,
                ..Default::default()
            };
            ctx.run(input, |ctx| {
                app.draw_fill_options_badge(ctx, egui::pos2(90.0, 80.0))
            })
        };
        let _ = frame(app, vec![]);
        let out = frame(app, vec![]);
        let update = out.platform_output.accesskit_update.unwrap();
        let bounds = update
            .nodes
            .iter()
            .map(|(_, node)| node)
            .find(|n| {
                n.role() == egui::accesskit::Role::MenuItem
                    && n.label().is_some_and(|l| l.contains("Ctrl+E"))
            })
            .expect("单列拖拽菜单应展示 Ctrl+E")
            .bounds()
            .unwrap();
        let pos = egui::pos2(
            ((bounds.x0 + bounds.x1) / 2.0) as f32,
            ((bounds.y0 + bounds.y1) / 2.0) as f32,
        );
        for pressed in [true, false] {
            let _ = frame(
                app,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
    }

    #[test]
    fn drag_flash_switch_preserves_original_inputs_filter_styles_and_history() {
        let env = TestEnv::new("drag-flash-history");
        let ctx = egui::Context::default();
        let mut app = fixture(&ctx);
        let mut original_style = app.wb.styles.get(0).clone();
        original_style.bold = true;
        let sid = app.wb.styles.intern(original_style);
        let dv = DataValidation {
            ranges: vec![(0, 1, 0, 1)],
            kind: DvKind::List,
            f1: r#""研发,销售,财务""#.into(),
            ..Default::default()
        };
        let sh = app.wb.sheet_mut(0);
        for (r, input) in [
            "张三-研发",
            "李四-销售",
            "王五-审计",
            "赵六-行政",
            "周七-人事",
            "吴八-采购",
            "郑九-财务",
        ]
        .into_iter()
        .enumerate()
        {
            sh.set(r as u32, 0, text(input));
        }
        sh.dv.push(dv.clone());
        sh.set_style(1, 1, sid);
        sh.set(2, 1, text("手工保留"));
        sh.set(
            3,
            1,
            Cell {
                value: Value::Text("".into()),
                formula: Some(r#"="""#.into()),
            },
        );
        sh.hidden_rows.insert(4);
        sh.hidden_rows_user.insert(5);
        assert!(app.smart_fill_to_mode_checked(6, true, FillMode::CopyCells, true));
        assert_eq!(app.wb.sheet(0).value(2, 1), text("研发").value);
        let drag_id = app.undo.top_undo_id();
        click_flash(&mut app, &ctx);
        assert!(app.editor.last_flash_fill.is_some(), "{}", app.status);
        assert!(app.editor.last_fill.is_none());
        let sh = app.wb.sheet(0);
        assert_eq!(sh.value(1, 1), text("销售").value);
        assert_eq!(sh.style_of(1, 1), sid);
        assert_eq!(sh.value(2, 1), text("手工保留").value);
        assert!(sh.input_state(3, 1).is_formula());
        assert!(sh.input_state(4, 1).is_empty());
        assert!(sh.input_state(5, 1).is_empty());
        assert_eq!(sh.value(6, 1), text("财务").value);
        assert_eq!(sh.dv, [dv]);
        let path = env.path("flash.xlsx");
        sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
        let reopened = sheetcore::xlsx::load(&path).unwrap();
        assert!(reopened.sheet(0).input_state(3, 1).is_formula());
        assert_eq!(reopened.sheet(0).value(1, 1), text("销售").value);
        app.do_undo(false);
        assert_eq!(app.undo.top_undo_id(), drag_id);
        assert_eq!(app.wb.sheet(0).value(2, 1), text("研发").value);
        assert_eq!(app.wb.sheet(0).style_of(1, 1), 0);
        app.do_undo(true);
        assert_eq!(app.wb.sheet(0).value(2, 1), text("手工保留").value);
        assert!(app.wb.sheet(0).input_state(3, 1).is_formula());
        assert_eq!(app.wb.sheet(0).style_of(1, 1), sid);
    }

    #[test]
    fn drag_flash_rejects_failed_inference_stale_targets_and_locks_atomically() {
        let _env = TestEnv::new("drag-flash-reject");
        let ctx = egui::Context::default();
        for case in [
            "no-source",
            "changed",
            "filter",
            "lock",
            "selection",
            "same",
        ] {
            let mut app = fixture(&ctx);
            if case != "no-source" {
                for (r, s) in ["张三-研发", "李四-销售", "王五-财务"]
                    .into_iter()
                    .enumerate()
                {
                    app.wb.sheet_mut(0).set(
                        r as u32,
                        0,
                        text(if case == "same" { "甲-研发" } else { s }),
                    );
                }
            }
            assert!(app.smart_fill_to_mode_checked(2, true, FillMode::CopyCells, true));
            match case {
                "changed" => app.wb.sheet_mut(0).set(2, 1, text("新输入")),
                "filter" => {
                    app.wb.sheet_mut(0).hidden_rows.insert(2);
                }
                "lock" => {
                    let now = app.lock_now();
                    app.doc.collab.locks.request(0, 2, 1, 93, "协作者", now);
                }
                "selection" => {
                    app.sel_end = (1, 1);
                }
                _ => {}
            }
            let before = (
                app.undo.top_undo_id(),
                app.doc_gen,
                app.wb.sheet(0).cell_version().clone(),
            );
            app.reapply_last_fill(FillMode::FlashFill);
            assert_eq!(
                before,
                (
                    app.undo.top_undo_id(),
                    app.doc_gen,
                    app.wb.sheet(0).cell_version().clone()
                ),
                "{case}"
            );
            assert_eq!(app.wb.sheet(0).value(1, 1), text("研发").value);
            assert_eq!(
                app.wb.sheet(0).value(2, 1),
                text(if case == "changed" {
                    "新输入"
                } else {
                    "研发"
                })
                .value
            );
            assert!(app.editor.last_fill.is_some(), "{case}");
            assert!(app.editor.last_flash_fill.is_none());
        }
    }
}
