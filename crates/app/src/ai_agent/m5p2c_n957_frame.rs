#![cfg(test)]
use super::*;

#[test]
fn m5p2c_957_full_frame_can_inspect_and_answer_the_right_approval() {
    use crate::ai_runtime::protocol::{ApprovalDecision, ApprovalRequest, Op, RiskLevel};
    let env = crate::test_env::TestEnv::new("approval-in-small-window");
    let _restore = env.chinese_controls();
    use egui::Event as E;
    fn scan(s: &egui::epaint::Shape, clip: Rect, seen: &mut Vec<(String, egui::Pos2)>) {
        match s {
            egui::epaint::Shape::Text(t) => {
                for row in &t.galley.rows {
                    let rect = row.rect.translate(t.pos.to_vec2());
                    if clip.contains(rect.center()) {
                        seen.push((row.text(), rect.center()));
                    }
                }
            }
            egui::epaint::Shape::Vec(v) => {
                for item in v {
                    scan(item, clip, seen)
                }
            }
            _ => {}
        }
    }
    for (w, h, n, expanded, approve) in [
        (920., 430., 54, true, false),
        (760., 420., 35, false, true),
        (760., 420., 0, true, false),
    ] {
        let ctx = egui::Context::default();
        let mut a = SheetApp::new_with_context(&ctx, None);
        let lang = if n == 0 {
            crate::i18n::AppLang::ZhCn
        } else {
            crate::i18n::AppLang::EnUs
        };
        a.app.prefs.lang = lang as u8;
        crate::i18n::set_current_lang(lang);
        a.workspace.has_open_workbook = true;
        a.workspace.show_start = false;
        a.app.autosave = false;
        a.app.prefs.backup_enabled = false;
        a.chrome.ribbon_collapsed = false;
        let (handle, rx, _events) =
            crate::ai_runtime::session::offline_steer_events_for_render_tests();
        a.ai.runtime_session = Some(handle);
        a.doc.collab.auto_share = false;
        a.ai.open = true;
        a.ai.bound_doc_uid = Some(a.doc_uid);
        a.ai.busy = true;
        a.ai.draft = "Keep this draft".into();
        a.ai.confirmation_label = Some("Count the records".into());
        a.ai.pending_approval = Some(ApprovalRequest {
            approval_id: 11,
            turn_id: 3,
            call_id: "test".into(),
            tool_name: "run_python".into(),
            risk: RiskLevel::DestructiveOrExternal,
            summary: "Count the records".into(),
            detail: Some(
                if approve {
                    "内置 Monty 沙箱"
                } else {
                    "本机隔离 Python"
                }
                .into(),
            ),
            suggested_session_rule: approve.then(|| {
                crate::ai_runtime::protocol::ApprovalRule::SandboxExportDir {
                    output_dir: env.path("Reports_Q4"),
                }
            }),
            preview: None,
            captured_revision: None,
        });
        a.ai.pending_python = Some(PendingPythonConfirm {
            summary: "Count".into(),
            code: format!("{}last = 24", "x = 1\n".repeat(23)),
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
        assert_eq!(a.ai.sandbox_mounts.len(), n);
        a.ai.sandbox_output_dir = Some(env.path("Reports_Q4"));
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(w, h));
        let frame = std::cell::RefCell::new(eframe::Frame::_new_kittest());
        let draw = |a: &mut SheetApp, events: Vec<E>| {
            let out = ctx.run(
                egui::RawInput {
                    events,
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| eframe::App::update(a, ctx, &mut *frame.borrow_mut()),
            );
            let panel = a.ai.ai_panel_rect.unwrap_or(screen).intersect(screen);
            let mut seen = Vec::new();
            for shape in &out.shapes {
                scan(&shape.shape, shape.clip_rect.intersect(panel), &mut seen);
            }
            seen
        };
        for _ in 0..8 {
            let _ = draw(&mut a, vec![]);
        }
        let seen = draw(&mut a, vec![]);
        let find = |labels: &[&str]| {
            seen.iter()
                .find(|(s, _)| labels.contains(&s.as_str()))
                .map(|(_, p)| *p)
                .unwrap_or_else(|| {
                    panic!(
                        "missing {labels:?} at {w}x{h}, panel={:?} {seen:?}",
                        a.ai.ai_panel_rect
                    )
                })
        };
        let _ = find(&["Confirm Python Script", "确认执行 Python 脚本"]);
        assert_eq!(crate::i18n::is_en(), n != 0);
        let allow = find(&["Approve", "允许本次"]);
        let deny = find(&["Deny", "拒绝"]);
        let anchor = find(&["Count the records"]);
        assert!(a.ai.ai_panel_rect.unwrap().height() < 160.);
        let mut inspected = String::new();
        for _ in 0..160 {
            let rows = draw(
                &mut a,
                vec![
                    E::PointerMoved(anchor),
                    E::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        delta: egui::vec2(0., -17.),
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
            assert!(rows.iter().any(|(_, p)| p.distance(allow) < 0.5));
            assert!(rows.iter().any(|(_, p)| p.distance(deny) < 0.5));
            for (s, _) in rows {
                inspected.push_str(&s);
            }
            if inspected.contains(if expanded {
                if n == 0 {
                    "填写拒绝原因"
                } else {
                    "Optional deny reason"
                }
            } else {
                "Remember for Session"
            }) {
                break;
            }
        }
        let expected_needles: [&str; 4] = if n == 0 {
            ["只读附带", "Reports_Q4", "隔离边界", "Python 脚本源码"]
        } else {
            [
                "Read-only attachments",
                "Reports_Q4",
                "Isolation boundary",
                "Python Script Source",
            ]
        };
        for needle in expected_needles {
            assert!(
                inspected.contains(needle),
                "{needle} unreachable at {w}x{h}: {inspected}"
            );
        }
        if n > 0 {
            let last = format!("{:03}_", n - 1);
            assert!(
                inspected.contains(&last),
                "{last} unreachable at {w}x{h}: {inspected}"
            );
        }
        if approve {
            assert!(inspected.contains("Remember for Session"));
        }
        if expanded {
            assert!(inspected.contains("last = 24"));
        }
        assert_eq!(a.ai.pending_approval.as_ref().unwrap().approval_id, 11);
        let click = |a: &mut SheetApp, pos| {
            let _ = draw(a, vec![E::PointerMoved(pos)]);
            for pressed in [true, false] {
                let _ = draw(
                    a,
                    vec![
                        E::PointerMoved(pos),
                        E::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                );
            }
        };
        if !approve {
            // Reach the optional field without moving the decision buttons.
            for _ in 0..9 {
                let _ = draw(
                    &mut a,
                    vec![
                        E::PointerMoved(anchor),
                        E::MouseWheel {
                            unit: egui::MouseWheelUnit::Point,
                            delta: egui::vec2(0., -16.),
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                );
            }
            let input = ctx
                .read_response(egui::Id::new("ai_deny_reason_input"))
                .unwrap();
            assert!(input.interact_rect.is_positive());
            click(&mut a, input.interact_rect.center());
            let _ = draw(&mut a, vec![E::Text("Review first".into())]);
            assert_eq!(a.ai.deny_reason_draft, "Review first");
        }
        click(&mut a, if approve { allow } else { deny });
        let decisions = rx
            .try_iter()
            .filter_map(|(op, _)| match op {
                Op::ResolveApproval {
                    approval_id,
                    decision,
                } => Some((approval_id, decision)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(
            matches!(decisions.as_slice(), [(11, ApprovalDecision::Approve)]) && approve
                || matches!(decisions.as_slice(), [(11, ApprovalDecision::Deny {reason})] if reason=="Review first")
                    && !approve,
            "expected one correct approval response at {w}x{h}: {decisions:?}"
        );
        assert!(a.ai.pending_approval.is_none());
        assert_eq!(a.ai.draft, "Keep this draft");
    }
}
