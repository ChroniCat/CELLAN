use super::*;
use std::sync::mpsc;

/// The confirmation card owns the materialized result. On approval only current
/// session, document, sheet, permissions and leases are checked on the UI thread.
pub(in crate::ai_agent) struct PreparedObject {
    plan: Plan,
    name: String,
    args: JsonValue,
    revision: (u64, u64, u64),
    identity: u64,
    session: Option<(String, u32)>,
}

fn room(app: &SheetApp) -> Option<(String, u32)> {
    app.net.as_ref().map(|n| (n.session_id.clone(), n.site))
}

pub(in crate::ai_agent) fn prepare_ai_object(
    app: &SheetApp,
    call: &ToolCallSpec,
    ctx: &eframe::egui::Context,
) -> Result<mpsc::Receiver<Result<PreparedObject, String>>, String> {
    let name = call.name.clone();
    if !matches!(name.as_str(), "manage_chart" | "manage_pivot") {
        return Err("未知的分析对象操作".into());
    }
    let args = call.arguments.clone();
    let (sheet, range) = command_target(app, &name, &args)?;
    let calculated = app
        .ai_calculated_workbook()
        .ok_or("工作簿仍有待计算的数据，请在计算完成后重试")?;
    let mut workbook = app.wb.clone();
    if !std::ptr::eq(calculated, &app.wb) {
        if calculated.sheets.len() != workbook.sheets.len() {
            return Err("工作表数量已变化，请重新计算".into());
        }
        for (live, shadow) in workbook.sheets.iter_mut().zip(&calculated.sheets) {
            if live.identity != shadow.identity {
                return Err("计算快照与目标工作表不匹配".into());
            }
            live.take_calculation(&mut shadow.clone());
        }
    }
    let live_revisions: Vec<_> = app
        .wb
        .sheets
        .iter()
        .map(|s| (s.identity, s.cell_revision()))
        .collect();
    let identity = workbook.sheet(sheet).identity;
    let session = room(app);
    let revision = app.ai_calc_revision();
    let (tx, rx) = mpsc::channel();
    let wake = ctx.clone();
    std::thread::Builder::new()
        .name("ai-object-preview".into())
        .spawn(move || {
            let result = analysis_objects::prepare(&workbook, &name, sheet, range, &args).and_then(
                |mut object| {
                    object.bind_live_revisions(&live_revisions)?;
                    Ok(PreparedObject {
                        plan: Plan {
                            sheet,
                            range,
                            command: Command::Object(object),
                        },
                        name,
                        args,
                        revision,
                        identity,
                        session,
                    })
                },
            );
            let _ = tx.send(result);
            wake.request_repaint();
        })
        .map_err(|e| format!("无法启动对象预览：{e}"))?;
    Ok(rx)
}

impl PreparedObject {
    fn validate(&self, app: &SheetApp) -> Result<(), String> {
        let room_blocked = self.name != "manage_pivot" && app.doc.collab.room_lost;
        if app.ai_calc_revision() != self.revision || room(app) != self.session || room_blocked {
            return Err("文档或协作会话已变化，请重新预览".into());
        }
        let (sheet, range) = command_target(app, &self.name, &self.args)?;
        let sh = app.wb.sheet(sheet);
        if sheet != self.plan.sheet || sh.identity != self.identity || range != self.plan.range {
            return Err("目标工作表或范围已变化，请重新预览".into());
        }
        let permission = if self.name == "manage_chart" {
            ProtOp::EditObjects
        } else {
            ProtOp::PivotTables
        };
        if sh.protection.as_ref().is_some_and(|p| !p.can(permission)) {
            return Err("工作表保护禁止该操作".into());
        }
        let Command::Object(object) = &self.plan.command else {
            unreachable!()
        };
        object.check_live(app, sheet)
    }

    pub(in crate::ai_agent) fn preview(
        &self,
        app: &SheetApp,
    ) -> Result<(String, AiPendingPreview), String> {
        self.validate(app)?;
        Ok(self.plan.preview(app))
    }

    pub(in crate::ai_agent) fn apply(self, app: &mut SheetApp) -> (String, JsonValue) {
        match self.validate(app).and_then(|()| self.plan.apply(app)) {
            Ok(data) => ("已应用预览中的分析对象".into(), data),
            Err(error) => (error.clone(), json!({"ok":false,"error":error})),
        }
    }
}
