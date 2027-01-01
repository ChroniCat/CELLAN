use super::*;
use crate::ai_sandbox::fs_guard::mount_specs_from_paths;
use crate::data_reorder::{sort_apps_with_baseline, until};
use crate::test_env::TestEnv;
use eframe::egui;

fn call(
    bridge: &mut WorkbookBridge,
    name: &str,
    args: Vec<JsonValue>,
    kwargs: JsonValue,
) -> JsonValue {
    let response = bridge.handle_call(HostRequest {
        name: name.into(),
        args,
        kwargs: serde_json::from_value(kwargs).unwrap(),
    });
    match response {
        HostResponse::Ok { value } => value,
        HostResponse::RangeData(data) => data.into_json(),
        HostResponse::Err { message, .. } => panic!("{name} failed: {message}"),
    }
}

fn photos(env: &TestEnv, count: usize) -> Vec<MountSpec> {
    let dir = env.path("photos");
    std::fs::create_dir_all(&dir).unwrap();
    let mut data = std::io::Cursor::new(Vec::new());
    image::RgbaImage::from_pixel(2, 2, image::Rgba([37, 125, 71, 255]))
        .write_to(&mut data, image::ImageFormat::Png)
        .unwrap();
    // Different file names are part of the image identity, even for identical bytes.
    for i in 0..count {
        std::fs::write(dir.join(format!("{i}.png")), data.get_ref()).unwrap();
    }
    mount_specs_from_paths(&[dir])
}

fn stage_images_only(app: &SheetApp, mounts: &[MountSpec], count: usize) -> WorkbookBridge {
    let mut bridge = WorkbookBridge::from_app(app, mounts, None).unwrap();
    let items: Vec<_> = (0..count)
        .map(|i| {
            json!({
                "row": i + 1, "col": 2, "path": format!("/input/{i}.png"),
            })
        })
        .collect();
    let result = call(
        &mut bridge,
        "wb_insert_images",
        vec![json!(items)],
        json!({"fit":"embed"}),
    );
    assert_eq!(result["inserted"], count);
    bridge
}

fn stage(app: &SheetApp, mounts: &[MountSpec], count: usize) -> WorkbookBridge {
    let mut bridge = stage_images_only(app, mounts, count);
    call(
        &mut bridge,
        "wb_set_cell",
        vec![json!(1), json!(2), JsonValue::Null],
        json!({"fill_hex":"#FFEED0"}),
    );
    bridge
}

fn assert_embedded(wb: &Workbook, count: usize) {
    assert_eq!(wb.cell_images.len(), count);
    assert_eq!(wb.cell_image_catalog.len(), count);
    assert_eq!(sheetcore::cell_images::formula_image_ids(wb).len(), count);
    for i in 0..count {
        let formula = wb.sheet(0).formula_of(i as u32, 1).unwrap();
        let id = formula.split('"').nth(1).unwrap();
        assert!(wb.cell_image_catalog.contains(id));
        assert_eq!(wb.cell_images[id].alt, format!("{i}.png"));
    }
    assert_eq!(
        wb.styles.get(wb.sheet(0).style_of(0, 1)).fill,
        Some([255, 238, 208])
    );
}

#[test]
fn embedded_batches_201_and_500_roundtrip_undo_redo() {
    let env = TestEnv::new("sbx-images-201-500");
    let mounts = photos(&env, 500);
    for count in [201, 500] {
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.ai.bound_doc_uid = Some(app.doc_uid);
        let original = Cell {
            value: Value::Number(42.),
            formula: Some("=40+2".into()),
        };
        app.wb.sheet_mut(0).set(0, 1, original.clone());
        let patch = stage(&app, &mounts, count).into_patch();
        let receipt = patch.commit_to_app(&mut app).unwrap();
        assert_eq!(receipt.undo_ids.len(), 1);
        assert_eq!(app.undo.depth(), (1, 0));
        assert_embedded(&app.wb, count);
        let path = env.path(&format!("images-{count}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
        assert_embedded(&sheetcore::xlsx::load(&path).unwrap(), count);
        app.wb.path = Some(path.clone());
        app.ai.messages.push(crate::ai_agent::AiMessage {
            role: crate::ai_agent::AiRole::Assistant,
            content: String::new(),
            reasoning: String::new(),
            reasoning_open: false,
            tool_logs: Vec::new(),
            timeline: Vec::new(),
            error: None,
            undo_ids: receipt.undo_ids,
            exported_files: Vec::new(),
        });
        app.undo_last_ai_change();
        assert_eq!(app.undo.depth(), (0, 1), "{}", app.ai.status_hint);
        assert!(app.wb.cell_images.is_empty() && app.wb.cell_image_catalog.is_empty());
        assert_eq!(app.wb.retired_cell_images.len(), count);
        assert_eq!(
            app.wb.sheet(0).formula_of(0, 1),
            original.formula.as_deref()
        );
        assert_eq!(app.wb.sheet(0).style_of(0, 1), 0);
        assert!((1..count).all(|r| app.wb.sheet(0).get(r as u32, 1).is_none()));
        sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
        let undone = sheetcore::xlsx::load(&path).unwrap();
        assert!(undone.cell_images.is_empty());
        assert_eq!(undone.sheet(0).formula_of(0, 1), Some("=40+2"));
        assert!(app.apply_undo(true), "{}", app.status);
        assert!(app.wb.retired_cell_images.is_empty());
        assert_embedded(&app.wb, count);
        sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
        assert_embedded(&sheetcore::xlsx::load(&path).unwrap(), count);
    }
}

#[test]
fn embedded_batch_rejects_conflict_and_preserves_existing_assets() {
    let env = TestEnv::new("sbx-images-history-conflict");
    let mounts = photos(&env, 4);
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    stage(&app, &mounts, 1)
        .into_patch()
        .commit_to_app(&mut app)
        .unwrap();
    let existing = app.wb.cell_images.clone();
    let before = (app.doc_gen, app.undo.depth(), app.wb.styles.len());
    let noop = stage(&app, &mounts, 1)
        .into_patch()
        .commit_to_app(&mut app)
        .unwrap();
    assert!(!noop.mutated_workbook && noop.undo_ids.is_empty());
    assert_eq!((app.doc_gen, app.undo.depth(), app.wb.styles.len()), before);
    app.wb.sheets.push(Sheet::new("Extra"));
    let mut hidden = stage(&app, &mounts, 3);
    call(
        &mut hidden,
        "wb_manage_sheet",
        vec![json!("switch"), json!("Extra")],
        json!({}),
    );
    app.wb
        .sheet_mut(1)
        .set_visibility(sheetcore::model::SheetVisibility::Hidden);
    assert!(
        hidden
            .into_patch()
            .commit_to_app(&mut app)
            .unwrap_err()
            .contains("隐藏")
    );
    assert_eq!((app.doc_gen, app.undo.depth(), app.wb.styles.len()), before);
    assert_eq!(app.wb.cell_images, existing);
    app.wb
        .sheet_mut(1)
        .set_visibility(sheetcore::model::SheetVisibility::Visible);
    let mut bridge = stage(&app, &mounts, 3);
    call(
        &mut bridge,
        "wb_insert_image",
        vec![json!(1), json!(2), json!("/input/3.png")],
        json!({"sheet":"Extra","fit":"embed"}),
    );
    let patch = bridge.into_patch();
    app.wb.sheet_mut(1).protection = Some(sheetcore::protection::SheetProtection {
        sheet: true,
        ..Default::default()
    });
    assert!(patch.commit_to_app(&mut app).is_err());
    assert_eq!((app.doc_gen, app.undo.depth(), app.wb.styles.len()), before);
    assert_eq!(app.wb.cell_images, existing);
    app.wb.sheet_mut(1).protection = None;
    let mut bridge = stage(&app, &mounts, 3);
    call(
        &mut bridge,
        "wb_insert_image",
        vec![json!(1), json!(2), json!("/input/3.png")],
        json!({"sheet":"Extra","fit":"embed"}),
    );
    let receipt = bridge.into_patch().commit_to_app(&mut app).unwrap();
    assert_eq!(receipt.undo_ids.len(), 1);
    let last = app.wb.sheet(1).get(0, 1).unwrap().into_owned();
    app.wb.sheet_mut(1).set(
        0,
        1,
        Cell {
            value: Value::Number(17.),
            formula: None,
        },
    );
    let depth = app.undo.depth();
    assert!(
        app.undo
            .undo_workbook(&mut app.wb, |_, _, _, _| true)
            .is_none()
    );
    assert_eq!(app.undo.depth(), depth);
    assert_eq!(app.wb.cell_images.len(), 4);
    assert!(app.wb.sheet(0).formula_of(1, 1).is_some());
    app.wb.sheet_mut(1).set(0, 1, last);
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.wb.cell_images, existing);
    assert!(app.wb.sheet(1).get(0, 1).is_none());
    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(app.wb.cell_images.len(), 4);
    assert!(app.wb.sheet(1).formula_of(0, 1).is_some());
}

#[test]
fn embedded_batch_room_sync_undo_redo_and_guest_rejection() {
    let env = TestEnv::new("sbx-images-room");
    let mounts = photos(&env, 201);
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});

    // 1) A N-1 host still supports ConditionalPaste image batches and guest undo/redo.
    let saved_neg = guest.net.as_ref().unwrap().protocol_negotiation();
    guest.net.as_ref().unwrap().set_protocol_negotiation_for_test(Some(
        sheetcore::sync::negotiate_with_current(
            sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
            sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED - 1,
        ),
    ));
    let guest_receipt = stage(&guest, &mounts, 3)
        .into_patch()
        .commit_to_app(&mut guest)
        .expect("Gen 7 guest embedded batch must succeed");
    let guest_tx = guest_receipt.pending_room_tx.unwrap();
    assert!(guest_receipt.undo_ids.is_empty() && !guest_receipt.mutated_workbook);
    until(&mut host, &mut guest, |h, g| {
        h.wb.cell_images.len() == 3 && h.wb.cell_images == g.wb.cell_images
    });
    assert_eq!(
        guest.poll_sandbox_image_receipt(guest_tx),
        Some(Ok(guest.undo.top_undo_id().unwrap()))
    );
    for app in [&host, &guest] {
        assert_embedded(&app.wb, 3);
    }
    assert!(guest.apply_undo(false), "{}", guest.status);
    until(&mut host, &mut guest, |h, g| {
        h.wb.cell_images.is_empty() && g.wb.cell_images.is_empty()
    });
    assert!(guest.apply_undo(true), "{}", guest.status);
    until(&mut host, &mut guest, |h, g| {
        h.wb.cell_images.len() == 3 && h.wb.cell_images == g.wb.cell_images
    });
    assert!(guest.apply_undo(false), "{}", guest.status);
    until(&mut host, &mut guest, |h, g| {
        h.wb.cell_images.is_empty() && g.wb.cell_images.is_empty()
    });

    // 2) Isolated permission rejections enforced for guest (without unrelated B1 fill/lock overlap):
    let orig_styles = guest.wb.styles.clone();
    let orig_b1_style = guest.wb.sheet(0).style_of(0, 1);
    let guest_undo_before = guest.undo.depth();
    let host_undo_before = host.undo.depth();
    let unlocked_sid = guest.wb.styles.intern(sheetcore::style::CellStyle {
        locked: false,
        ..Default::default()
    });

    //    (a) Protected sheet with EditObjects denied ONLY (B1 unlocked, FormatCells allowed, no fill write)
    guest.wb.sheet_mut(0).set_style(0, 1, unlocked_sid);
    let mut prot_no_obj = sheetcore::protection::SheetProtection::new_with_password("");
    prot_no_obj.perms.edit_objects = false;
    prot_no_obj.objects = true;
    prot_no_obj.perms.format_cells = true;
    guest.wb.sheet_mut(0).protection = Some(prot_no_obj);
    let no_obj_err = stage_images_only(&guest, &mounts, 1)
        .into_patch()
        .commit_to_app(&mut guest)
        .unwrap_err();
    assert!(
        no_obj_err.contains("受保护")
            && no_obj_err.contains("AI Python 插入图片")
            && !no_obj_err.contains("锁定单元格")
            && !no_obj_err.contains("AI Python 脚本写入"),
        "expected EditObjects-only rejection, got: {no_obj_err}"
    );
    assert!(guest.wb.cell_images.is_empty() && host.wb.cell_images.is_empty());
    assert!(guest.wb.sheet(0).get(0, 1).is_none());
    assert_eq!(guest.wb.sheet(0).style_of(0, 1), unlocked_sid);
    assert_eq!(guest.undo.depth(), guest_undo_before);
    assert_eq!(host.undo.depth(), host_undo_before);
    assert!(guest.doc.collab.shift_intro.conditional_queue.is_empty());

    //    (b) Protected sheet with locked target cell B1 ONLY (EditObjects + FormatCells allowed, no fill write)
    guest.wb.sheet_mut(0).set_style(0, 1, 0);
    let mut prot_locked_cell = sheetcore::protection::SheetProtection::new_with_password("");
    prot_locked_cell.perms.edit_objects = true;
    prot_locked_cell.objects = false;
    prot_locked_cell.perms.format_cells = true;
    guest.wb.sheet_mut(0).protection = Some(prot_locked_cell);
    let locked_err = stage_images_only(&guest, &mounts, 1)
        .into_patch()
        .commit_to_app(&mut guest)
        .unwrap_err();
    assert!(
        locked_err.contains("受保护")
            && locked_err.contains("锁定单元格")
            && locked_err.contains("AI Python 脚本写入")
            && !locked_err.contains("AI Python 插入图片"),
        "expected locked-cell content rejection, got: {locked_err}"
    );
    assert!(guest.wb.cell_images.is_empty() && host.wb.cell_images.is_empty());
    assert!(guest.wb.sheet(0).get(0, 1).is_none());
    assert_eq!(guest.wb.sheet(0).style_of(0, 1), 0);
    assert_eq!(guest.undo.depth(), guest_undo_before);
    assert_eq!(host.undo.depth(), host_undo_before);
    assert!(guest.doc.collab.shift_intro.conditional_queue.is_empty());

    //    (c) Protected sheet with FormatCells denied ONLY (EditObjects allowed, B1 unlocked, fill write present)
    guest.wb.sheet_mut(0).set_style(0, 1, unlocked_sid);
    let mut prot_no_fmt = sheetcore::protection::SheetProtection::new_with_password("");
    prot_no_fmt.perms.edit_objects = true;
    prot_no_fmt.objects = false;
    prot_no_fmt.perms.format_cells = false;
    guest.wb.sheet_mut(0).protection = Some(prot_no_fmt);
    let fmt_err = stage(&guest, &mounts, 1)
        .into_patch()
        .commit_to_app(&mut guest)
        .unwrap_err();
    assert!(
        fmt_err.contains("受保护")
            && fmt_err.contains("没有AI Python 脚本写入的权限")
            && !fmt_err.contains("锁定单元格")
            && !fmt_err.contains("AI Python 插入图片"),
        "expected FormatCells-only rejection, got: {fmt_err}"
    );
    assert!(guest.wb.cell_images.is_empty() && host.wb.cell_images.is_empty());
    assert!(guest.wb.sheet(0).get(0, 1).is_none());
    assert_eq!(guest.wb.sheet(0).style_of(0, 1), unlocked_sid);
    assert!(guest.wb.styles.get(unlocked_sid).fill.is_none());
    assert_eq!(guest.undo.depth(), guest_undo_before);
    assert_eq!(host.undo.depth(), host_undo_before);
    assert!(guest.doc.collab.shift_intro.conditional_queue.is_empty());

    guest.wb.styles = orig_styles;
    guest.wb.sheet_mut(0).set_style(0, 1, orig_b1_style);
    guest.wb.sheet_mut(0).protection = None;

    //    (d) Gen 6 (retired) host negotiation cleanly rejects guest embedded batch with upgrade guidance
    guest.net.as_ref().unwrap().set_protocol_negotiation_for_test(Some(
        sheetcore::sync::negotiate_with_current(6, 5),
    ));
    let gen5_err = stage_images_only(&guest, &mounts, 1)
        .into_patch()
        .commit_to_app(&mut guest)
        .unwrap_err();
    assert!(gen5_err.contains("升级"), "expected upgrade guidance: {gen5_err}");
    guest
        .net
        .as_ref()
        .unwrap()
        .set_protocol_negotiation_for_test(saved_neg);
    assert!(host.wb.cell_images.is_empty() && guest.wb.cell_images.is_empty());
    assert!(guest.wb.sheet(0).get(0, 1).is_none());
    assert_eq!(guest.undo.depth(), guest_undo_before);

    // 3) Mixed unsupported host edit + full 201-image host batch & undo/redo
    let mut unsupported = stage(&host, &mounts, 2);
    call(
        &mut unsupported,
        "wb_set_row_height",
        vec![json!(1), json!(80)],
        json!({}),
    );
    assert!(unsupported.into_patch().commit_to_app(&mut host).is_err());
    assert!(host.wb.cell_images.is_empty() && host.undo.depth() == (0, 0));
    assert!(host.doc.collab.shift_intro.conditional_queue.is_empty());
    let before_width = host.wb.sheet(0).cols.size(1);
    let mut bridge = stage(&host, &mounts, 201);
    call(
        &mut bridge,
        "wb_set_col_width",
        vec![json!(2), json!(128)],
        json!({}),
    );
    let receipt = bridge.into_patch().commit_to_app(&mut host).unwrap();
    let tx = receipt.pending_room_tx.unwrap();
    assert!(receipt.undo_ids.is_empty() && !receipt.mutated_workbook);
    assert!(host.poll_sandbox_image_receipt(tx).is_none());
    until(&mut host, &mut guest, |h, g| {
        h.wb.cell_images.len() == 201 && h.wb.cell_images == g.wb.cell_images
    });
    assert_eq!(
        host.poll_sandbox_image_receipt(tx),
        Some(Ok(host.undo.top_undo_id().unwrap()))
    );
    for app in [&host, &guest] {
        assert_embedded(&app.wb, 201);
        assert_eq!(app.wb.sheet(0).cols.size(1), 128.);
    }
    assert!(host.apply_undo(false), "{}", host.status);
    until(&mut host, &mut guest, |h, g| {
        h.wb.cell_images.is_empty() && g.wb.cell_images.is_empty()
    });
    for app in [&host, &guest] {
        assert!(app.wb.sheet(0).formula_of(0, 1).is_none());
        assert!(app.wb.cell_image_catalog.is_empty());
        assert_eq!(app.wb.sheet(0).cols.size(1), before_width);
    }
    assert!(host.apply_undo(true), "{}", host.status);
    until(&mut host, &mut guest, |h, g| {
        h.wb.cell_images.len() == 201 && h.wb.cell_images == g.wb.cell_images
    });
    assert_embedded(&guest.wb, 201);
    assert_eq!(guest.wb.sheet(0).cols.size(1), 128.);
}

#[test]
fn embedded_batch_local_undo_then_room_redo() {
    use sheetcore::sync::{Cursor, Peer};
    let env = TestEnv::new("sbx-images-new-room");
    let mounts = photos(&env, 3);
    let mut host = SheetApp::new_with_context(&egui::Context::default(), None);
    let mut guest = SheetApp::new_with_context(&egui::Context::default(), None);
    host.wb.path = Some(env.path("host.xlsx"));
    guest.wb.path = Some(env.path("guest.xlsx"));
    stage(&host, &mounts, 3)
        .into_patch()
        .commit_to_app(&mut host)
        .unwrap();
    assert!(host.apply_undo(false));
    let (net, port) = crate::net::host_for_test(1, "Host", "doc", "sort");
    let mut peer = Peer::new(1);
    peer.seed_workbook(&host.wb);
    net.seed_snapshot(
        &peer,
        &host.wb,
        Cursor {
            site: 1,
            name: "Host".into(),
            color: 1,
            sheet: 0,
            row: 0,
            col: 0,
            end_row: None,
            end_col: None,
        },
    );
    host.net = Some(net);
    host.doc.collab.peer = Some(peer);
    host.undo.begin_host_history(1);
    guest.net = Some(
        crate::net::join(
            2,
            "Guest".into(),
            "doc".into(),
            &format!("127.0.0.1:{port}"),
            "sort".into(),
        )
        .unwrap(),
    );
    guest.doc.collab.peer = Some(Peer::new(2));
    guest.undo.set_site(2);
    until(&mut host, &mut guest, |_, g| {
        g.doc.collab.joined_doc && !g.doc.collab.in_snapshot
    });
    assert!(guest.wb.cell_images.is_empty());
    assert!(host.apply_undo(true), "{}", host.status);
    until(&mut host, &mut guest, |h, g| {
        h.wb.cell_images.len() == 3 && h.wb.cell_images == g.wb.cell_images
    });
    assert_embedded(&guest.wb, 3);
    assert!(host.apply_undo(false), "{}", host.status);
    until(&mut host, &mut guest, |h, g| {
        h.wb.cell_images.is_empty() && g.wb.cell_images.is_empty()
    });
}

#[test]
fn embedded_room_ai_undo_waits_for_each_receipt_and_leaves_manual_edits() {
    let env = TestEnv::new("sbx-images-room-ai-undo");
    let mounts = photos(&env, 3);
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
    host.ai.bound_doc_uid = Some(host.doc_uid);
    host.ai.messages.push(crate::ai_agent::AiMessage {
        role: crate::ai_agent::AiRole::Assistant,
        content: String::new(),
        reasoning: String::new(),
        reasoning_open: false,
        tool_logs: Vec::new(),
        timeline: Vec::new(),
        error: None,
        undo_ids: Vec::new(),
        exported_files: Vec::new(),
    });
    for count in 1..=3 {
        let patch = stage(&host, &mounts, count).into_patch();
        let tx = patch
            .commit_to_app(&mut host)
            .unwrap()
            .pending_room_tx
            .unwrap();
        until(&mut host, &mut guest, |h, g| {
            h.wb.cell_images.len() == count && h.wb.cell_images == g.wb.cell_images
        });
        let entry = host.poll_sandbox_image_receipt(tx).unwrap().unwrap();
        // The first edit precedes the AI group and must never be undone with it.
        if count > 1 {
            host.ai.messages[0].undo_ids.push(entry);
        }
    }
    assert!(host.apply_undo(false));
    until(&mut host, &mut guest, |h, g| {
        h.wb.cell_images.len() == 2 && h.wb.cell_images == g.wb.cell_images
    });
    assert_eq!(host.ai.messages[0].undo_ids.len(), 2);
    assert!(host.doc.collab.shift_intro.resume_ai_undo.is_none());
    assert!(host.apply_undo(true));
    until(&mut host, &mut guest, |h, g| {
        h.wb.cell_images.len() == 3 && h.wb.cell_images == g.wb.cell_images
    });
    host.undo_last_ai_change();
    assert_eq!(host.ai.messages[0].undo_ids.len(), 2);
    until(&mut host, &mut guest, |h, g| {
        h.wb.cell_images.len() == 1 && h.wb.cell_images == g.wb.cell_images
    });
    assert_eq!(host.undo.depth(), (1, 2));
    assert!(host.ai.messages[0].undo_ids.is_empty());
    assert_embedded(&host.wb, 1);
}

#[test]
fn floating_image_batch_room_sync_host_and_guest_undo_redo_and_mixed_split() {
    let env = TestEnv::new("sbx-floating-images-room");
    let mounts = photos(&env, 3);
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});

    // 1) Mixed floating picture + cell edit in collaboration must be rejected cleanly (split rule).
    let mut mixed = WorkbookBridge::from_app(&guest, &mounts, None).unwrap();
    call(
        &mut mixed,
        "wb_insert_image",
        vec![json!(1), json!(1), json!("/input/0.png")],
        json!({"fit": "contain"}),
    );
    call(
        &mut mixed,
        "wb_set_cell",
        vec![json!(2), json!(1), json!("混写")],
        json!({}),
    );
    assert!(
        mixed.into_patch().commit_to_app(&mut guest).is_err(),
        "mixed floating picture + cell edit in collab must ask AI to split"
    );
    assert!(guest.wb.sheet(0).pictures.is_empty());
    assert!(!guest.net.as_ref().unwrap().pending_structure());

    // 2) Guest floating picture insert submits Gen 5 CanvasObjectsPatch, awaits receipt, syncs to both peers!
    let mut guest_bridge = WorkbookBridge::from_app(&guest, &mounts, None).unwrap();
    call(
        &mut guest_bridge,
        "wb_insert_image",
        vec![json!(1), json!(2), json!("/input/0.png")],
        json!({"fit": "contain"}),
    );
    let receipt = guest_bridge.into_patch().commit_to_app(&mut guest).unwrap();
    assert!(receipt.pending_canvas_objects);
    let guest_tx = receipt.pending_room_tx.unwrap();
    assert!(receipt.undo_ids.is_empty() && !receipt.mutated_workbook);
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheet(0).pictures.len() == 1 && g.wb.sheet(0).pictures.len() == 1
    });
    assert!(guest.undo.room_tx_undo_id(guest_tx).is_some());
    assert_eq!(host.wb.sheet(0).pictures[0].name, "0.png");
    assert_eq!(guest.wb.sheet(0).pictures[0].name, "0.png");
    assert!(host.wb.sheet(0).pictures[0].data.is_some());

    // 3) Host floating picture insert also commits via CanvasObjectsPatch and syncs to guest!
    let mut host_bridge = WorkbookBridge::from_app(&host, &mounts, None).unwrap();
    call(
        &mut host_bridge,
        "wb_insert_image",
        vec![json!(5), json!(2), json!("/input/1.png")],
        json!({"fit": "contain"}),
    );
    let host_receipt = host_bridge.into_patch().commit_to_app(&mut host).unwrap();
    assert!(host_receipt.pending_canvas_objects);
    let host_tx = host_receipt.pending_room_tx.unwrap();
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheet(0).pictures.len() == 2 && g.wb.sheet(0).pictures.len() == 2
    });
    assert!(host.undo.room_tx_undo_id(host_tx).is_some());
    assert_eq!(guest.wb.sheet(0).pictures[1].name, "1.png");

    // 4) Host undo/redo & Guest undo/redo on floating pictures converge cleanly across peers!
    assert!(host.apply_undo(false), "{}", host.status);
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheet(0).pictures.len() == 1 && g.wb.sheet(0).pictures.len() == 1
    });
    assert!(guest.apply_undo(false), "{}", guest.status);
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheet(0).pictures.is_empty() && g.wb.sheet(0).pictures.is_empty()
    });
    assert!(guest.apply_undo(true), "{}", guest.status);
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheet(0).pictures.len() == 1 && g.wb.sheet(0).pictures.len() == 1
    });
    assert_eq!(host.wb.sheet(0).pictures[0].name, "0.png");
}

#[test]
fn m5p3d2_887_embedded_image_protection_guards_isolated_with_positive_control() {
    let env = TestEnv::new("m5p3d2-887-img-perm");
    let mounts = photos(&env, 2);

    // 1) All-allowed positive controls on a protected sheet in a live collaboration room:
    //    (1a) Image-only batch succeeds when EditObjects=true, B1 is unlocked, even with FormatCells=false.
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
        let unlocked = wb.styles.intern(sheetcore::style::CellStyle {
            locked: false,
            ..Default::default()
        });
        wb.sheet_mut(0).set_style(0, 1, unlocked);
        let mut prot = sheetcore::protection::SheetProtection::new_with_password("");
        prot.perms.edit_objects = true;
        prot.objects = false;
        prot.perms.format_cells = false;
        wb.sheet_mut(0).protection = Some(prot);
    });
    let unlocked_sid = guest.wb.sheet(0).style_of(0, 1);
    assert!(!guest.wb.styles.get(unlocked_sid).locked);

    let ok_img_receipt = stage_images_only(&guest, &mounts, 1)
        .into_patch()
        .commit_to_app(&mut guest)
        .expect("all-allowed image-only batch on protected sheet must succeed");
    let ok_img_tx = ok_img_receipt.pending_room_tx.unwrap();
    until(&mut host, &mut guest, |h, g| {
        h.wb.cell_images.len() == 1 && h.wb.cell_images == g.wb.cell_images
    });
    assert!(guest.poll_sandbox_image_receipt(ok_img_tx).unwrap().is_ok());
    for app in [&host, &guest] {
        assert_eq!(app.wb.cell_images.len(), 1);
        assert!(app.wb.sheet(0).formula_of(0, 1).is_some_and(|f| f.contains("DISPIMG")));
        assert!(app.wb.styles.get(app.wb.sheet(0).style_of(0, 1)).fill.is_none());
    }
    assert_eq!(guest.undo.depth(), (1, 0));
    assert!(guest.apply_undo(false), "{}", guest.status);
    until(&mut host, &mut guest, |h, g| {
        h.wb.cell_images.is_empty() && g.wb.cell_images.is_empty()
    });
    assert!(guest.wb.sheet(0).get(0, 1).is_none());
    assert_eq!(guest.undo.depth(), (0, 1));

    //    (1b) Image + B1 fill batch succeeds when EditObjects=true, B1 is unlocked, and FormatCells=true.
    for app in [&mut host, &mut guest] {
        app.wb.sheet_mut(0).protection.as_mut().unwrap().perms.format_cells = true;
    }
    let ok_styled_receipt = stage(&guest, &mounts, 1)
        .into_patch()
        .commit_to_app(&mut guest)
        .expect("all-allowed image+fill batch on protected sheet must succeed");
    let ok_styled_tx = ok_styled_receipt.pending_room_tx.unwrap();
    until(&mut host, &mut guest, |h, g| {
        h.wb.cell_images.len() == 1 && h.wb.cell_images == g.wb.cell_images
    });
    assert!(guest.poll_sandbox_image_receipt(ok_styled_tx).unwrap().is_ok());
    for app in [&host, &guest] {
        assert_embedded(&app.wb, 1);
    }
    assert!(guest.apply_undo(false), "{}", guest.status);
    until(&mut host, &mut guest, |h, g| {
        h.wb.cell_images.is_empty() && g.wb.cell_images.is_empty()
    });

    // 2) Local single-user positive control + isolated verification of all 3 protection guards:
    let mut local = SheetApp::new_with_context(&egui::Context::default(), None);
    let local_unlocked = local.wb.styles.intern(sheetcore::style::CellStyle {
        locked: false,
        ..Default::default()
    });
    local.wb.sheet_mut(0).set_style(0, 1, local_unlocked);
    let mut prot = sheetcore::protection::SheetProtection::new_with_password("");
    prot.perms.edit_objects = true;
    prot.objects = false;
    prot.perms.format_cells = true;
    local.wb.sheet_mut(0).protection = Some(prot.clone());

    //    (2a) Positive control: all 3 permissions satisfied -> commits & undoes cleanly.
    let receipt = stage(&local, &mounts, 1)
        .into_patch()
        .commit_to_app(&mut local)
        .expect("local protected sheet with all permissions allowed must succeed");
    assert_eq!(receipt.undo_ids.len(), 1);
    assert_embedded(&local.wb, 1);
    assert_eq!(local.undo.depth(), (1, 0));
    assert!(local.apply_undo(false), "{}", local.status);
    assert!(local.wb.cell_images.is_empty());
    assert!(local.wb.sheet(0).get(0, 1).is_none());
    assert_eq!(local.wb.sheet(0).style_of(0, 1), local_unlocked);
    let undo_baseline = local.undo.depth();

    //    (2b) Guard 1 isolated: EditObjects=false ONLY (B1 unlocked, FormatCells=true, image-only).
    let mut p_no_obj = prot.clone();
    p_no_obj.perms.edit_objects = false;
    p_no_obj.objects = true;
    local.wb.sheet_mut(0).protection = Some(p_no_obj);
    let err_obj = stage_images_only(&local, &mounts, 1)
        .into_patch()
        .commit_to_app(&mut local)
        .unwrap_err();
    assert!(
        err_obj.contains("受保护")
            && err_obj.contains("AI Python 插入图片")
            && !err_obj.contains("锁定单元格")
            && !err_obj.contains("AI Python 脚本写入"),
        "guard 1 must reject solely on EditObjects: {err_obj}"
    );
    assert!(local.wb.cell_images.is_empty());
    assert!(local.wb.sheet(0).get(0, 1).is_none());
    assert_eq!(local.wb.sheet(0).style_of(0, 1), local_unlocked);
    assert_eq!(local.undo.depth(), undo_baseline);

    //    (2c) Guard 2 isolated: locked target cell B1 ONLY (EditObjects=true, FormatCells=true, image-only).
    local.wb.sheet_mut(0).set_style(0, 1, 0);
    local.wb.sheet_mut(0).protection = Some(prot.clone());
    let err_locked = stage_images_only(&local, &mounts, 1)
        .into_patch()
        .commit_to_app(&mut local)
        .unwrap_err();
    assert!(
        err_locked.contains("受保护")
            && err_locked.contains("锁定单元格")
            && err_locked.contains("AI Python 脚本写入")
            && !err_locked.contains("AI Python 插入图片"),
        "guard 2 must reject solely on locked target cell: {err_locked}"
    );
    assert!(local.wb.cell_images.is_empty());
    assert!(local.wb.sheet(0).get(0, 1).is_none());
    assert_eq!(local.wb.sheet(0).style_of(0, 1), 0);
    assert_eq!(local.undo.depth(), undo_baseline);

    //    (2d) Guard 3 isolated: FormatCells=false ONLY (EditObjects=true, B1 unlocked, image + fill).
    local.wb.sheet_mut(0).set_style(0, 1, local_unlocked);
    let mut p_no_fmt = prot;
    p_no_fmt.perms.format_cells = false;
    local.wb.sheet_mut(0).protection = Some(p_no_fmt);
    let err_fmt = stage(&local, &mounts, 1)
        .into_patch()
        .commit_to_app(&mut local)
        .unwrap_err();
    assert!(
        err_fmt.contains("受保护")
            && err_fmt.contains("没有AI Python 脚本写入的权限")
            && !err_fmt.contains("锁定单元格")
            && !err_fmt.contains("AI Python 插入图片"),
        "guard 3 must reject solely on FormatCells: {err_fmt}"
    );
    assert!(local.wb.cell_images.is_empty());
    assert!(local.wb.sheet(0).get(0, 1).is_none());
    assert_eq!(local.wb.sheet(0).style_of(0, 1), local_unlocked);
    assert!(local.wb.styles.get(local_unlocked).fill.is_none());
    assert_eq!(local.undo.depth(), undo_baseline);
}
