#![cfg(test)]
use super::*;

#[test]
fn m5p2c_957_approval_controls_survive_long_attachment_lists() {
    use crate::ai_runtime::protocol::{ApprovalRequest, RiskLevel};
    let env = crate::test_env::TestEnv::new("ocr-panel07");
    let _restore = env.chinese_controls();
    fn scan(s: &egui::epaint::Shape, rect: egui::Rect, hit: &mut [usize; 4]) {
        match s {
            egui::epaint::Shape::Text(t) => {
                let tx = t.galley.text();
                if !t.visual_bounding_rect().intersects(rect) {
                    return;
                }
                if ["允许本次", "Approve"].contains(&tx) {
                    hit[0] += 1;
                }
                if ["拒绝", "Deny"].contains(&tx) {
                    hit[1] += 1;
                }
                if tx.contains("只读附带") || tx.contains("隔离边界") || tx.contains("导出目录：")
                {
                    hit[2] += 1;
                }
                if tx.contains("Confirm Python Script") {
                    hit[3] += 1;
                }
            }
            egui::epaint::Shape::Vec(v) => {
                for el in v {
                    scan(el, rect, hit)
                }
            }
            _ => {}
        }
    }
    for (h, n, expanded) in [
        (900., 0, false),
        (900., 0, true),
        (590., 0, true),
        (430., 0, false),
        (800., 35, false),
        (800., 35, true),
        (590., 54, true),
        (430., 54, false),
        (900., 54, false),
        (1200., 54, false),
    ] {
        let ctx = egui::Context::default();
        let mut a = SheetApp::new_with_context(&ctx, None);
        crate::i18n::set_current_lang(crate::i18n::AppLang::EnUs);
        a.workspace.has_open_workbook = true;
        a.workspace.show_start = false;
        a.app.autosave = false;
        a.doc.collab.auto_share = false;
        a.ai.open = true;
        a.ai.bound_doc_uid = Some(a.doc_uid);
        a.ai.busy = true;
        a.ai.confirmation_label = Some("Count the records".into());
        a.ai.pending_approval = Some(ApprovalRequest {
            approval_id: 11,
            turn_id: 3,
            call_id: "test".into(),
            tool_name: "run_python".into(),
            risk: RiskLevel::DestructiveOrExternal,
            summary: "Count the records".into(),
            detail: Some("Python".into()),
            suggested_session_rule: None,
            preview: None,
            captured_revision: None,
        });
        a.ai.pending_python = Some(PendingPythonConfirm {
            summary: "Count".into(),
            code: "x = 1\n".repeat(24),
            code_open: expanded,
        });
        let files = (0..n)
            .map(|i| {
                let f = env.path(&format!(
                    "annual_report_branch_no_2026_{i:03}_supplement.csv"
                ));
                std::fs::write(&f, b"item,amount\n01,150").unwrap();
                f
            })
            .collect::<Vec<_>>();
        let uid = a.doc_uid;
        a.ai.mount_dropped_sandbox_dirs(uid, files);
        let screen = egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(if n == 54 && h < 800. { 920. } else { 1300. }, h),
        );
        let mut hit = [0; 4];
        for _ in 0..4 {
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| a.draw_ai_panel(ctx),
            );
            hit = [0; 4];
            for s in &out.shapes {
                scan(&s.shape, screen.intersect(s.clip_rect), &mut hit);
            }
        }
        assert!(
            hit[0] > 0 && hit[1] > 0 && hit[3] > 0,
            "h={h} n={n} expanded={expanded} {hit:?}"
        );
        assert_eq!(a.ai.pending_approval.as_ref().unwrap().approval_id, 11);
    }
}
