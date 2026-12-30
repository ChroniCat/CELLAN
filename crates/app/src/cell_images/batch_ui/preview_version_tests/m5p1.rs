#![cfg(test)]
use super::*;
use sheetcore::image_batch::{IndexedImageFile, plan_match_insert};

/// 扫描停在上限时，唯一候选可能只是先读到的那一个。
#[test]
fn m5p1_1357_a_cut_short_folder_scan_cannot_be_inserted_from_the_dialog() {
    let env = TestEnv::new("m5p1-1357-dialog");
    let _controls = env.chinese_controls();
    env.sc("SC_AUTO_SHARE", "0");
    let dir = env.path("pictures");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("sku.png"), png(27)).unwrap();

    let mut v = Frames::new();
    v.a.wb.sheet_mut(0).set(0, 0, text("编号"));
    v.a.wb.sheet_mut(0).set(1, 0, text("sku"));
    v.start_match(&dir, 1);
    v.wait("one match", |v| v.pos("插入 1 张图片").is_some());

    let files = || {
        vec![IndexedImageFile {
            path: dir.join("sku.png"),
            file_name: "sku.png".into(),
            stem: "sku".into(),
            ext: "png".into(),
            size_bytes: 1,
        }]
    };
    let opts = v.d().match_opts.clone();
    let plan = plan_match_insert(&v.a.wb, 0, files(), true, &opts, &|| false).unwrap();
    assert_eq!((plan.matched_count, plan.unconfirmed_count), (0, 1));
    v.d().match_preview.as_mut().unwrap().1 = Ok(plan.clone());
    v.frame(vec![]);
    v.frame(vec![]);
    assert!(v.pos("插入 1 张图片").is_none(), "{:?}", v.labels);
    assert!(v.pos("开始插图").is_some());
    assert!(v.labels.iter().any(|(s, _)| s.contains("没有扫描完")), "{:?}", v.labels);
    assert!(v.labels.iter().any(|(s, _)| s == "待确认"), "{:?}", v.labels);

    // 按钮点下去也不会启动，直接调用写入入口同样拒绝。
    let at = v.pos("开始插图").unwrap();
    for pressed in [true, false] {
        v.frame(vec![
            Event::PointerMoved(at),
            Event::PointerButton { pos: at, pressed, button: PointerButton::Primary, modifiers: Default::default() },
        ]);
    }
    assert!(v.idle());
    let stamp = SheetCommitStamp::capture(v.a.doc_uid, v.a.workspace.wb_epoch, &v.a.wb, 0).unwrap();
    let refused = spawn_match_decode_job(&v.a.wb, stamp, &plan, opts, false).wait();
    assert!(refused.err().is_some_and(|e| e.to_string().contains("没有可插入的匹配图片")));
    assert_eq!(v.a.wb.sheet(0).formula_of(1, 1), None);
    assert_eq!(v.a.undo.depth(), (0, 0));

    // 目录完整读完后照常插入。
    v.d().match_preview = None;
    v.wait("one match again", |v| v.pos("插入 1 张图片").is_some());
    v.click("插入 1 张图片");
    v.wait("inserted", |v| v.idle() && v.a.wb.sheet(0).formula_of(1, 1).is_some());
    assert_eq!(embedded_red(&v.a.wb, 1, 1), 27);
}
