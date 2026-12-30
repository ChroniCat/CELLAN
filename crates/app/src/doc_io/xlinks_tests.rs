use super::*;
use sheetcore::model::{Cell, Value};
use sheetcore::xlinks::{BookFilter, ExternalBook};

fn discard_with_dialog(app:&mut crate::SheetApp,idx:usize)->bool{
 let ctx=egui::Context::default();ctx.enable_accesskit();crate::install_fonts(&ctx);
 app.request_close_tab(idx);
 let mut t=0.0;
 let mut frame=|a:&mut crate::SheetApp,events|{
  t+=0.05;
  ctx.run(egui::RawInput{screen_rect:Some(egui::Rect::from_min_size(egui::Pos2::ZERO,egui::vec2(1220.,840.))),time:Some(t),events,..Default::default()},|ctx|a.tab_close_confirm_dialog(ctx))
 };
 frame(app,vec![]);let out=frame(app,vec![]);
 let pos=out.platform_output.accesskit_update.and_then(|tree|tree.nodes.iter().find_map(|(_,n)|{
  if n.label()!=Some("不保存"){return None;}
  let b=n.bounds()?;Some(egui::pos2(((b.x0+b.x1)*0.5)as f32,((b.y0+b.y1)*0.5)as f32))
 }));
 let before=app.workspace.tabs.len();
 if let Some(pos)=pos{
  frame(app,vec![egui::Event::PointerMoved(pos)]);
  for pressed in [true,false]{
   frame(app,vec![egui::Event::PointerButton{pos,pressed,button:egui::PointerButton::Primary,modifiers:egui::Modifiers::NONE}]);
  }
 }
 app.workspace.tabs.len()<before
}

#[test]
fn external_reference_history_tracks_undo_beyond_the_previous_32_step_cutoff() {
    use sheetcore::{structural::Structural,transform::CoordTransform,tx::TxIntent};
    let env=crate::test_env::TestEnv::new("m3-link-history");
    env.sc("SC_AUTO_SHARE","0");
    for n in [32,33,40] {
        let (mut a,_,_)=setup_container_tracking_tabs(&env,&format!("source-{n}.xlsx"),false);
        a.switch_tab(0);
        a.app.autosave=false;
        a.undo.limit=64;
        for _ in 0..n {
            a.execute_local_tx(TxIntent::Transform(CoordTransform::from_structural(
                0,&Structural::InsertCols{at:5,n:1})),Some("插入列".into()),(0,0,5)).unwrap();
        }
        a.switch_tab(1);
        let moved=a.wb.sheet(0).formula_of(3,3).unwrap().to_owned();
        assert!(!moved.contains("$T:$T"));
        a.switch_tab(0);
        for _ in 0..n { assert!(crate::structural_ops::apply_undo(&mut *a,false)); }
        assert_eq!(a.wb.sheet(0).value(3,19),Value::text("已放行"));
        a.switch_tab(1);
        drain_silent_recalc(&mut a);
        assert_eq!(a.wb.sheet(0).formula_of(3,3),Some("=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$T:$T)"));
        assert_eq!(a.wb.sheet(0).value(3,3),Value::text("已放行"));
        a.switch_tab(0);
        for _ in 0..n { assert!(crate::structural_ops::apply_undo(&mut *a,true)); }
        a.switch_tab(1);
        assert_eq!(a.wb.sheet(0).formula_of(3,3),Some(moved.as_str()));
    }
}

#[test]
fn repoint_external_link_prevents_old_sources_undo_and_redo_from_moving_the_new_reference() {
    use sheetcore::{structural::Structural,transform::CoordTransform,tx::TxIntent};
    use crate::test_env::FixtureSheets;
    let env=crate::test_env::TestEnv::new("m3-repoint");
    env.sc("SC_AUTO_SHARE","0");
    let (mut a,_,_)=setup_container_tracking_tabs(&env,"one.xlsx",false);
    a.switch_tab(0);
    a.execute_local_tx(TxIntent::Transform(CoordTransform::from_structural(
        0,&Structural::InsertCols{at:5,n:1})),Some("插入列".into()),(0,0,5)).unwrap();
    a.switch_tab(1);
    let second=env.path("two.xlsx");
    a.open_in_new_tab(PathBuf::new());
    let second_uid=a.doc_uid;
    a.wb.path=Some(second.clone());
    a.wb.fixture_sheet_mut(0).name="货柜追踪".into();
    for (c,value) in [(2,Value::text("CNT-001")),(19,Value::Number(750.)),(20,Value::Number(775.))] {
        a.wb.fixture_sheet_mut(0).set(3,c,Cell { value,formula:None });
    }
    sheetcore::xlsx::save_atomic(&second,&a.wb).unwrap();
    a.switch_tab(1);
    let shifted=a.wb.sheet(0).formula_of(3,3).unwrap().to_owned();
    assert!(shifted.contains("$U:$U"));
    let (target,abs)=xlink_file_targets(a.wb.path.as_deref(),&second).unwrap();
    a.wb.links[0].target=target;
    a.wb.links[0].abs=Some(abs);
    let key=(a.doc_uid,1);
    a.app.xlink_tab_uids.insert(key,second_uid);
    a.app.xlink_resolved.insert(key,Some(second));
    for redo in [false,true] {
        a.switch_tab(0);
        assert!(crate::structural_ops::apply_undo(&mut *a,redo));
        a.switch_tab(1);
        sync_xlinks_from_open_tabs(&mut *a,None);
        drain_silent_recalc(&mut a);
        sheetcore::formula::recalc_all_force(&mut a.wb);
        assert_eq!(a.wb.sheet(0).formula_of(3,3),Some(shifted.as_str()));
        assert_eq!(a.wb.sheet(0).value(3,3),Value::Number(775.));
    }
}

#[test]
fn discard_rewinds_only_unpersisted_matching_downstream_references() {
    use sheetcore::tx::{SheetTabIntent,TxIntent};
    let env=crate::test_env::TestEnv::new("m3-discard-links");
    env.sc("SC_AUTO_SHARE","0");
    for edit in [true,false] {
        let (mut a,path,_)=setup_container_tracking_tabs(&env,&format!("source-{edit}.xlsx"),false);
        a.app.autosave=false;
        a.sel=(0,0); a.sel_end=a.sel;
        a.begin_edit(Some("771".into())); assert!(a.commit_edit(None));
        a.switch_tab(0);
        a.wb.sheets.push(sheetcore::Sheet::new("Other"));
        sheetcore::xlsx::save_atomic(&path,&a.wb).unwrap();
        a.execute_local_tx(TxIntent::SheetTab(SheetTabIntent::Delete{index:0}),
            Some("删除表".into()),(0,0,0)).unwrap();
        a.switch_tab(1);
        drain_silent_recalc(&mut a);
        assert!(a.wb.sheet(0).formula_of(3,3).unwrap().contains("#REF!"));
        if edit {
            a.sel=(3,3); a.sel_end=a.sel;
            a.begin_edit(Some("=5+12".into())); assert!(a.commit_edit(None));
        }
        let history=a.undo.depth();
        let uid=a.doc_uid;
        assert!(discard_with_dialog(&mut a,0));
        assert_eq!(a.doc_uid,uid);
        assert_eq!(a.undo.depth(),history);
        assert_eq!(a.wb.sheet(0).value(0,0),Value::Number(771.));
        assert!(a.app.xlink_ref_history.is_empty());
        let f=if edit { "=5+12" } else { "=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$T:$T)" };
        assert_eq!(a.wb.sheet(0).formula_of(3,3),Some(f));
        let out=env.path(&format!("report-{edit}.xlsx"));
        sheetcore::xlsx::save_atomic(&out,&a.wb).unwrap();
        assert_eq!(sheetcore::xlsx::load(&out).unwrap().sheet(0).formula_of(3,3),Some(f));
    }
}

#[test]
fn discarding_the_open_source_invalidates_a_previously_accepted_disk_stamp() {
    use crate::test_env::FixtureSheets;
    let env=crate::test_env::TestEnv::new("m3-disk-stamp");
    env.sc("SC_AUTO_SHARE","0");
    let ctx=egui::Context::default();
    let path=env.path("amount.xlsx");
    let mut source=sheetcore::Workbook::new_blank();
    source.fixture_sheet_mut(0).set(0,0,Cell{value:Value::Number(10.),formula:None});
    sheetcore::xlsx::save_atomic(&path,&source).unwrap();
    let mut a=crate::SheetApp::new_with_context(&ctx,None);
    a.workspace.show_start=false;
    a.workspace.has_open_workbook=true;
    a.app.autosave=false;
    a.doc.collab.auto_share=false;
    a.wb.path=Some(env.path("summary.xlsx"));
    a.wb.links.push(ExternalBook { index:1,target:"amount.xlsx".into(),sheets:vec!["Sheet1".into()],..Default::default() });
    a.wb.fixture_sheet_mut(0).set(0,0,Cell{value:Value::Empty,formula:Some("=[1]Sheet1!A1*2".into())});
    let uid=a.doc_uid;
    let wait=|a:&mut crate::SheetApp,value:f64| {
        let start=Instant::now();
        while a.wb.links[0].cache.get(&(0,0,0))!=Some(&Value::Number(value))
            || !a.app.xlink_stamps.contains_key(&(uid,1)) {
            poll_auto_xlinks(a,&ctx);
            assert!(start.elapsed() < Duration::from_secs(15),"{} {:?}",a.status,a.wb.links[0].cache.get(&(0,0,0)));
            std::thread::sleep(Duration::from_millis(10));
        }
        drain_silent_recalc(a);
        assert_eq!(a.wb.sheet(0).value(0,0),Value::Number(value*2.));
    };
    wait(&mut a,10.);
    a.open_in_new_tab(PathBuf::new());
    a.wb=sheetcore::xlsx::load(&path).unwrap();
    a.sel=(0,0); a.sel_end=a.sel;
    a.begin_edit(Some("55".into())); assert!(a.commit_edit(None));
    a.switch_tab(0);
    sync_xlinks_from_open_tabs(&mut *a,None);
    drain_silent_recalc(&mut a);
    assert_eq!(a.wb.sheet(0).value(0,0),Value::Number(110.));
    assert!(discard_with_dialog(&mut a,1));
    assert!(!a.app.xlink_stamps.contains_key(&(uid,1)));
    wait(&mut a,10.);
    let out=env.path("roundtrip.xlsx");
    sheetcore::xlsx::save_atomic(&out,&a.wb).unwrap();
    let saved=sheetcore::xlsx::load(&out).unwrap();
    assert_eq!(saved.links[0].cache.get(&(0,0,0)),Some(&Value::Number(10.)));
    assert_eq!(saved.sheet(0).value(0,0),Value::Number(20.));
}

fn after_room_link(
    host: &mut crate::SheetApp, guest: &mut crate::SheetApp, ctx: &egui::Context,
    ready: impl Fn(&crate::SheetApp, &crate::SheetApp) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        for app in [&mut *host, &mut *guest] {
            app.poll_net();
            app.poll_queued_paste();
            app.start_silent_recalc(ctx);
            app.poll_silent_recalc();
        }
        if ready(host, guest) { return; }
        assert!(Instant::now() < deadline, "host={} guest={} receipt={:?}",
            host.status, guest.status,
            guest.doc.collab.shift_intro.conditional_queue.front().map(|q| q.test_state()));
        std::thread::sleep(Duration::from_millis(4));
    }
}

fn linked_clip_round_trip(room: bool, many: bool, level: usize, conflict: bool) {
    use crate::test_env::{FixtureSheets as _, TestEnv};
    use sheetcore::{Workbook, Sheet, CellRef, xlsx};
    let env = TestEnv::new("m3-clip-source");
    env.sc("SC_AUTO_SHARE","0");
    let ctx = egui::Context::default();
    crate::clear_test_clipboard();
    let mut initial = Workbook::new_blank();
    initial.path = Some(env.path("shared.xlsx"));
    initial.fixture_sheet_mut(0).set(1,1,Cell {
        formula: Some(if many { "=C1+E1" } else { "=C1" }.into()), ..Default::default()
    });
    sheetcore::formula::recalc_all_force(&mut initial);
    let (mut peer, mut user) = if room {
        let (h,g) = start_collab_pair_for_xlink_test(initial,"shared.xlsx");
        (Some(h),g)
    } else {
        let mut a = crate::SheetApp::new_with_context(&ctx,None);
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.wb = initial;
        (None,a)
    };
    let dest_uid = user.doc_uid;
    user.app.autosave = false;
    user.doc.collab.auto_share = false;
    user.open_in_new_tab(PathBuf::new());
    let src_uid = user.doc_uid;
    assert_ne!(dest_uid, src_uid);
    user.wb.path = Some(env.path("other.xlsx"));
    user.wb.sheets.push(Sheet::new("Prices"));
    user.wb.fixture_sheet_mut(1).set(0,0,Cell { value: Value::Number(371.), ..Default::default() });
    let src = user.wb.fixture_sheet_mut(0);
    src.name = "First".into();
    src.set(0,0,Cell { formula: Some("=Prices!$A$1".into()), ..Default::default() });
    if level >= 1 {
        src.notes.insert(CellRef::new(0,0), sheetcore::notes::Note {
            r:0,c:0,author:"QA".into(),text:"sample".into()
        });
    }
    if level >= 2 {
        src.dv.push(sheetcore::dv::DataValidation {
            ranges: vec![(0,0,0,0)], kind: sheetcore::dv::DvKind::Whole,
            f1: "1".into(), f2: "420".into(), ..Default::default()
        });
    }
    sheetcore::formula::recalc_all_force(&mut user.wb);
    xlsx::save_atomic(user.wb.path.as_deref().unwrap(),&user.wb).unwrap();
    user.sel = (0,0);
    user.sel_end = (1024,0);
    user.clip_copy(false,&ctx);
    assert!(user.clipboard.clip.as_ref().unwrap().deferred.is_some());
    crate::doc_io::tabs::switch_tab(&mut *user,0);
    assert_eq!(user.doc_uid,dest_uid);
    user.sel = (0,2);
    user.sel_end = if many { (1024,2) } else { (0,2) };
    if many {
        user.doc.view.extra_sel = vec![(0,4,1024,4)];
        user.doc.view.bump_extra_sel_rev();
    }
    if conflict {
        let h = peer.as_mut().unwrap();
        h.wb.fixture_sheet_mut(0).set(0,2,Cell { value: Value::Number(719.), ..Default::default() });
        h.recalc_and_broadcast(&[(0,0,2)]);
    }
    let depth = user.undo.depth();
    let stamp = user.clipboard.clip_stamp.clone();
    user.clip_paste(false,stamp);
    let accepted = |w: &Workbook| {
        let s = w.sheet(0);
        w.links.len()==1 && s.value(0,2)==Value::Number(371.)
            && (!many || s.value(0,4)==Value::Number(371.))
            && s.value(1,1)==Value::Number(if many { 742. } else { 371. })
    };
    if let Some(h) = peer.as_mut() {
        assert!(user.wb.links.is_empty() && h.wb.links.is_empty());
        assert!(user.app.xlink_tab_uids.get(&(dest_uid,1)).is_none());
        assert_eq!(user.undo.depth(),depth);
        assert!(user.last_forward_paste_tx().is_some(),"{}",user.status);
        if conflict {
            after_room_link(h,&mut user,&ctx,|_,a| {
                a.wb.sheet(0).value(0,2)==Value::Number(719.)
                    && a.doc.collab.shift_intro.conditional_queue.front()
                        .is_some_and(|q| q.test_state().starts_with("Conflict"))
            });
            assert_eq!(user.undo.depth(),depth);
            assert!(user.app.xlink_tab_uids.get(&(dest_uid,1)).is_none());
            for (i,book) in [&h.wb,&user.wb].into_iter().enumerate() {
                assert!(book.links.is_empty());
                let s = book.sheet(0);
                assert_eq!(s.value(0,2),Value::Number(719.));
                assert_eq!(s.value(0,4),Value::Empty);
                assert!(s.notes.is_empty() && s.dv.is_empty());
                let file = env.path(&format!("declined-{i}.xlsx"));
                xlsx::save_atomic(&file,book).unwrap();
                assert!(xlsx::load(&file).unwrap().links.is_empty());
            }
            return;
        }
        after_room_link(h,&mut user,&ctx,|a,b| {
            accepted(&a.wb) && accepted(&b.wb)
                && b.doc.collab.shift_intro.conditional_queue.is_empty()
        });
    } else {
        // Only poll work already scheduled by the paste. An explicit F9 here masks the defect.
        let deadline = Instant::now() + Duration::from_secs(10);
        while user.tasks.needs_full || user.doc.calc.bg_recalc_rx.is_some() {
            user.start_silent_recalc(&ctx);
            user.poll_silent_recalc();
            assert!(Instant::now()<deadline,"{}",user.status);
            std::thread::sleep(Duration::from_millis(4));
        }
    }
    assert!(accepted(&user.wb),"{}",user.status);
    assert_eq!(user.app.xlink_tab_uids.get(&(dest_uid,1)),Some(&src_uid));
    for (i,book) in std::iter::once(&user.wb).chain(peer.iter().map(|a| &a.wb)).enumerate() {
        let verify = |w:&Workbook| {
            assert!(accepted(w));
            assert_eq!(w.links[0].cache.get(&(1,0,0)),Some(&Value::Number(371.)));
            for col in if many { vec![2,4] } else { vec![2] } {
                let sh = w.sheet(0);
                assert!(sh.formula_of(0,col).unwrap().contains("[1]Prices"));
                assert_eq!(sh.notes.contains_key(&CellRef::new(0,col)),level>=1);
                assert_eq!(sheetcore::dv::find(&sh.dv,0,col).is_some(),level>=2);
            }
        };
        verify(book);
        let file = env.path(&format!("accepted-{i}.xlsx"));
        xlsx::save_atomic(&file,book).unwrap();
        let sheet = String::from_utf8(xlsx::read_part(&file,"xl/worksheets/sheet1.xml").unwrap()).unwrap();
        for key in if many { vec!["C1","E1"] } else { vec!["C1"] } {
            let attr = format!(r#"r="{key}""#);
            let cell = sheet.split_once(attr.as_str()).and_then(|(_,v)| v.split_once("</c>"))
                .map(|(v,_)| v).expect("serialized formula cell");
            assert!(cell.contains("<f"));
            let cache = cell.split_once("<v>").and_then(|(_,v)| v.split_once("</v>"))
                .and_then(|(v,_)| v.parse::<f64>().ok());
            assert_eq!(cache,Some(371.),"persisted cache {key}");
        }
        let mut reread = xlsx::load(&file).unwrap();
        verify(&reread);
        sheetcore::formula::recalc_all_force(&mut reread);
        verify(&reread);
    }
    if let Some(h) = peer.as_mut() {
        assert!(user.apply_undo(false));
        after_room_link(h,&mut user,&ctx,|a,b| [a,b].iter().all(|x| {
            let s=x.wb.sheet(0);
            x.wb.links.is_empty() && s.notes.is_empty() && s.dv.is_empty()
                && s.formula_of(0,2).is_none() && s.formula_of(0,4).is_none()
        }));
        assert!(user.apply_undo(true));
        after_room_link(h,&mut user,&ctx,|a,b| accepted(&a.wb) && accepted(&b.wb));
    } else {
        assert!(user.apply_undo_single(false));
        assert!(user.wb.sheet(0).formula_of(0,2).is_none());
        assert!(user.apply_undo_single(true));
        assert!(accepted(&user.wb));
    }
}

#[test]
fn linked_plain_paste_calculates_multi_area_and_dependent_before_first_save() {
    for many in [false,true] {
        linked_clip_round_trip(false,many,0,false);
        linked_clip_round_trip(true,many,0,false);
    }
}

#[test]
fn linked_multi_area_paste_waits_for_room_receipt_and_preserves_comments() {
    for level in [1,2] {
        linked_clip_round_trip(true,true,level,false);
    }
}

#[test]
fn linked_paste_conflict_keeps_history_notes_validation_and_source_unpublished() {
    for many in [false,true] {
        linked_clip_round_trip(true,many,2,true);
    }
    linked_clip_round_trip(true,false,2,false);
}

#[test]
fn linked_rename_rejects_conflicting_formula_names_rules_and_metadata_together() {
    use crate::test_env::FixtureSheets as _;
    use sheetcore::tx::{SheetTabIntent, TxIntent};
    let env=crate::test_env::TestEnv::new("m3-rename-source");
    env.sc("SC_AUTO_SHARE","0");
    for conflict in [true,false] {
        let source=env.path("other.xlsx");
        let output=env.path("shared.xlsx");
        let (target,abs)=xlink_file_targets(Some(&output),&source).unwrap();
        let mut initial=sheetcore::Workbook::new_blank();
        initial.path=Some(output);
        initial.links.push(ExternalBook {
            index:1,target,abs:Some(abs),sheets:vec!["Sheet1".into()],..Default::default()
        });
        initial.names.push(("ExtVal".into(), None, "[1]Sheet1!$A$2".into()));
        let sh=initial.fixture_sheet_mut(0);
        sh.set(0,0,Cell { formula:Some("=[1]Sheet1!A2".into()), ..Default::default() });
        sh.cf.dxfs.push(sheetcore::cf::Dxf::default());
        sh.cf.blocks.push(sheetcore::cf::CfBlock {
            ranges:vec![(0,0,0,0)],pivot:false,rules:vec![sheetcore::cf::CfRule {
                priority:1,stop:false,kind:sheetcore::cf::CfKind::Expr {
                    formula:"=[1]Sheet1!A2>0".into(),dxf:0
                }
            }]
        });
        let (mut h,mut g)=start_collab_pair_for_xlink_test(initial,"shared.xlsx");
        let dep_uid=g.doc_uid;
        g.open_in_new_tab(PathBuf::new());
        g.wb.path=Some(source);
        g.wb.fixture_sheet_mut(0).name="Sheet1".into();
        g.wb.fixture_sheet_mut(0).set(1,0,Cell { value:Value::Number(42.),..Default::default() });
        let sid=g.doc_uid;
        g.app.xlink_tab_uids.insert((dep_uid,1),sid);
        if conflict {
            h.wb.fixture_sheet_mut(0).set(0,0,Cell { value:Value::Number(719.),..Default::default() });
            h.recalc_and_broadcast(&[(0,0,0)]);
        }
        g.execute_local_tx(TxIntent::SheetTab(SheetTabIntent::Rename {
            index:0,name:"DataNew".into()
        }),Some("重命名".into()),(0,0,0)).unwrap();
        let deadline=Instant::now()+Duration::from_secs(8);
        loop {
            h.poll_net();
            let mut done=false;
            let _=g.with_parked_doc_shielded(0,|a| {
                a.poll_net();
                a.poll_queued_paste();
                done=if conflict {
                    a.wb.sheet(0).value(0,0)==Value::Number(719.)
                        && a.doc.collab.shift_intro.conditional_queue.front()
                            .is_some_and(|q| q.test_state().starts_with("Conflict"))
                } else {
                    a.doc.collab.shift_intro.conditional_queue.is_empty()
                        && a.wb.names[0].2.contains("DataNew")
                };
            });
            if done && (conflict || h.wb.names[0].2.contains("DataNew")) { break; }
            assert!(Instant::now()<deadline,"{conflict}: {}",h.status);
            std::thread::sleep(Duration::from_millis(4));
        }
        let crate::doc_session::TabSlot::Parked(dep)=&g.workspace.tabs[0] else {panic!()};
        for w in [&h.wb,&dep.core.wb] {
            let sheet=if conflict {"Sheet1"} else {"DataNew"};
            assert_eq!(w.links[0].sheets[0],sheet);
            assert!(w.names[0].2.contains(sheet));
            let sh=w.sheet(0);
            let sheetcore::cf::CfKind::Expr { formula, .. }=&sh.cf.blocks[0].rules[0].kind else {panic!()};
            assert!(formula.contains(sheet));
            if conflict { assert_eq!(sh.value(0,0), Value::Number(719.)); }
            else { assert!(sh.formula_of(0,0).unwrap().contains(sheet)); }
        }
    }
}

#[test]
fn open_link_repoint_same_named_workbooks_and_close_bound_source() {
    let env = crate::test_env::TestEnv::new("xlink-same-name");
    let mut app = crate::SheetApp::new_with_context(&egui::Context::default(), None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    let first = env.path("a").join("data.xlsx");
    let second = env.path("b").join("data.xlsx");
    app.wb.path = Some(first.clone());
    app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(11.0), formula: None });
    app.open_in_new_tab(PathBuf::new());
    app.wb.path = Some(second.clone());
    app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(22.0), formula: None });
    app.open_in_new_tab(PathBuf::new());
    app.wb.path = Some(env.path("summary.xlsx"));
    let (target, abs) = xlink_file_targets(app.wb.path.as_deref(), &first).unwrap();
    app.wb.links.push(ExternalBook { index: 1, target, abs: Some(abs), ..Default::default() });
    let filters = [BookFilter { any_ref: true, fallback_all: true, ..Default::default() }];
    assert_eq!(sync_xlinks_from_open_tabs_inline_with_filters(&mut *app, &filters).len(), 1);
    assert_eq!(app.wb.links[0].cache[&(0, 0, 0)], Value::Number(11.0));
    let (target, abs) = xlink_file_targets(app.wb.path.as_deref(), &second).unwrap();
    app.wb.links[0].target = target;
    app.wb.links[0].abs = Some(abs);
    assert_eq!(sync_xlinks_from_open_tabs_inline_with_filters(&mut *app, &filters).len(), 1);
    assert_eq!(app.wb.links[0].cache[&(0, 0, 0)], Value::Number(22.0));
    assert!(sync_xlinks_from_open_tabs_inline_with_filters(&mut *app, &filters).is_empty());
    let key = (app.doc_uid, 1);
    assert!(app.app.xlink_tab_gens.contains_key(&key));
    app.force_close_tab(1);
    assert!(!app.app.xlink_tab_gens.contains_key(&key));
    assert!(sync_xlinks_from_open_tabs_inline_with_filters(&mut *app, &filters).is_empty());
    assert_eq!(app.wb.links[0].cache[&(0, 0, 0)], Value::Number(22.0));
}

#[test]
fn xlink_file_targets_emits_ooxml_iri_and_sync_preserves_imported_wps_target() {
    let env = crate::test_env::TestEnv::new("xlink-unicode-iri-preserve");
    let src_dir = env.path("居家").join("直销货柜");
    let rpt_dir = env.path("报表");
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::create_dir_all(&rpt_dir).unwrap();

    let src_path = src_dir.join("货柜跟踪表.xlsx");
    let rpt_path = rpt_dir.join("应收账款明细.xlsx");
    let sub_src = rpt_dir.join("子目录").join("预算 100%20#1.xlsx");

    // 1. Cross-directory Chinese path emits raw UTF-8 IRI (no %E5/%E8 mojibake for WPS/Excel).
    let (target, abs) = xlink_file_targets(Some(&rpt_path), &src_path).unwrap();
    assert!(target.starts_with("file:///"), "target={target}");
    assert!(target.contains("居家/直销货柜/货柜跟踪表.xlsx"), "target={target}");
    assert!(!target.contains("%E5") && !target.contains("%E8"), "target={target}");
    assert_eq!(target, abs);

    // 2. Relative subdirectory path keeps raw UTF-8 Chinese and escapes ASCII space/%/#.
    let (rel_target, rel_abs) = xlink_file_targets(Some(&rpt_path), &sub_src).unwrap();
    assert_eq!(rel_target, "子目录/预算%20100%2520%231.xlsx");
    assert!(rel_abs.ends_with("/子目录/预算%20100%2520%231.xlsx"), "rel_abs={rel_abs}");

    // 3. Imported WPS link (with existing part & relative target, abs=None) must NOT have its
    //    target clobbered when syncing against the live open source tab, and must resolve %20/#/% too.
    let mut app = crate::SheetApp::new_with_context(&egui::Context::default(), None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.wb.path = Some(src_path.clone());
    app.wb.sheets[0].name = "货柜跟踪表".into();
    app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(70344.0), formula: None });
    app.open_in_new_tab(PathBuf::new());
    app.wb.path = Some(sub_src.clone());
    app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(888.0), formula: None });
    app.open_in_new_tab(PathBuf::new());
    app.wb.path = Some(rpt_path.clone());

    let wps_imported_target = r"..\居家\直销货柜\货柜跟踪表.xlsx".to_string();
    app.wb.links.push(ExternalBook {
        index: 1,
        part: "xl/externalLinks/externalLink1.xml".into(),
        target: wps_imported_target.clone(),
        abs: None,
        sheets: vec!["货柜跟踪表".into()],
        ..Default::default()
    });
    app.wb.links.push(ExternalBook {
        index: 2,
        part: "xl/externalLinks/externalLink2.xml".into(),
        target: rel_target.clone(),
        abs: None,
        sheets: vec!["Sheet1".into()],
        ..Default::default()
    });

    let filters = [
        BookFilter { any_ref: true, fallback_all: true, ..Default::default() },
        BookFilter { any_ref: true, fallback_all: true, ..Default::default() },
    ];
    let changed = sync_xlinks_from_open_tabs_inline_with_filters(&mut *app, &filters);
    assert_eq!(changed.len(), 2, "both open Chinese/special-char tabs must sync: {changed:?}");
    assert_eq!(app.wb.links[0].cache[&(0, 0, 0)], Value::Number(70344.0));
    assert_eq!(app.wb.links[1].cache[&(0, 0, 0)], Value::Number(888.0));
    assert_eq!(
        app.wb.links[0].target, wps_imported_target,
        "imported WPS relative target must not be overwritten by open-tab sync"
    );
    assert_eq!(app.wb.links[0].abs.as_deref(), Some(abs.as_str()));
    assert_eq!(app.wb.links[1].target, rel_target);
}

#[cfg(test)]
fn drain_silent_recalc(app: &mut crate::SheetApp) {
    let egui_ctx = egui::Context::default();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        crate::recalc_sched::start_silent_recalc(app, &egui_ctx);
        crate::recalc_sched::poll_silent_recalc(app);
        if app.doc.calc.bg_recalc_rx.is_none() && !app.tasks.needs_full {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for background recalc (needs_full={}, rx_some={})",
            app.tasks.needs_full,
            app.doc.calc.bg_recalc_rx.is_some()
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[cfg(test)]
fn setup_container_tracking_tabs(
    env: &crate::test_env::TestEnv,
    src_file: &str,
    encoded_target: bool,
) -> (Box<crate::SheetApp>, PathBuf, PathBuf) {
    let mut app = crate::SheetApp::new_with_context(&egui::Context::default(), None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;

    let src_path = env.path(src_file);
    let rep_path = env.path("报表.xlsx");

    // Tab 0: source workbook (`货柜追踪`) with keys in col C (2) and values in col T (19)
    app.wb.path = Some(src_path.clone());
    let src_uid = app.doc_uid;
    app.wb.sheets[0].name = "货柜追踪".into();
    app.wb.sheets[0].set(0, 2, Cell { value: Value::Text("单号".into()), formula: None });
    app.wb.sheets[0].set(0, 19, Cell { value: Value::Text("状态".into()), formula: None });
    app.wb.sheets[0].set(3, 2, Cell { value: Value::Text("CNT-001".into()), formula: None });
    app.wb.sheets[0].set(3, 19, Cell { value: Value::Text("已放行".into()), formula: None });
    app.wb.sheets[0].set(4, 2, Cell { value: Value::Text("CNT-002".into()), formula: None });
    app.wb.sheets[0].set(4, 19, Cell { value: Value::Text("在途".into()), formula: None });

    // Tab 1: dependent report workbook referencing Tab 0
    app.open_in_new_tab(PathBuf::new());
    app.wb.path = Some(rep_path.clone());
    let (target, abs) = if encoded_target {
        let enc: String = src_file
            .as_bytes()
            .iter()
            .map(|&b| {
                if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_') {
                    (b as char).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect();
        (enc, None)
    } else {
        let (t, a) = xlink_file_targets(Some(&rep_path), &src_path).unwrap();
        (t, Some(a))
    };
    app.wb.links.push(ExternalBook {
        index: 1,
        target,
        abs,
        sheets: vec!["货柜追踪".into()],
        ..Default::default()
    });
    app.wb.sheets[0].set(3, 2, Cell { value: Value::Text("CNT-001".into()), formula: None });
    app.wb.sheets[0].set(4, 2, Cell { value: Value::Text("CNT-002".into()), formula: None });
    app.wb.sheets[0].set(
        3,
        3,
        Cell {
            value: Value::Empty,
            formula: Some("=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$T:$T)".into()),
        },
    );
    app.wb.sheets[0].set(
        3,
        4,
        Cell {
            value: Value::Empty,
            formula: Some(
                format!(
                    "=XLOOKUP(C4,[{src_file}]货柜追踪!$C:$C,[{src_file}]货柜追踪!$T:$T)"
                )
                .into(),
            ),
        },
    );
    app.sel = (3, 3);
    app.sel_end = (14, 3);
    crate::fill_ops::fill_down(&mut *app);

    let _ = sync_xlinks_from_open_tabs(&mut *app, None);
    assert_eq!(
        app.app.xlink_tab_uids.get(&(app.doc_uid, 1)).copied(),
        Some(src_uid),
        "open-tab link sync must bind link [1] to Tab 0"
    );
    crate::recalc_sched::request_silent_bg_recalc(&mut *app);
    drain_silent_recalc(&mut app);
    assert_eq!(app.wb.sheets[0].value(3, 3), Value::Text("已放行".into()));
    assert_eq!(app.wb.sheets[0].value(4, 3), Value::Text("在途".into()));
    assert_eq!(app.wb.sheets[0].value(3, 4), Value::Text("已放行".into()));
    app.wb.dirty = false;
    (app, src_path, rep_path)
}

#[test]
fn cross_book_insert_col_updates_xlookup_shared_formulas_recalcs_and_roundtrips_xlsx() {
    use sheetcore::structural::Structural;
    use sheetcore::transform::CoordTransform;
    use sheetcore::tx::TxIntent;

    let env = crate::test_env::TestEnv::new("xlink-insert-col-xlookup");
    let src_file = "货柜追踪_20261218_2217.xlsx";
    let (mut app, _src_path, rep_path) = setup_container_tracking_tabs(&env, src_file, false);

    // Switch to Tab 0 (source) and insert 1 column at col F (index 5), pushing T -> U.
    crate::doc_io::tabs::switch_tab(&mut *app, 0);
    app.execute_local_tx(
        TxIntent::Transform(CoordTransform::from_structural(
            0,
            &Structural::InsertCols { at: 5, n: 1 },
        )),
        Some("插入列".into()),
        (0, 0, 5),
    )
    .expect("insert col in source workbook");
    assert_eq!(app.wb.sheets[0].value(3, 20), Value::Text("已放行".into()));

    // Switch back to Tab 1 (report): formulas must have shifted to `$U:$U` and values must still resolve!
    crate::doc_io::tabs::switch_tab(&mut *app, 1);
    drain_silent_recalc(&mut app);
    assert!(app.wb.dirty, "dependent workbook must be marked dirty after ref propagation");
    assert_eq!(
        app.wb.sheets[0].formula_of(3, 3).as_deref(),
        Some("=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$U:$U)")
    );
    assert_eq!(
        app.wb.sheets[0].formula_of(4, 3).as_deref(),
        Some("=XLOOKUP(C5,[1]货柜追踪!$C:$C,[1]货柜追踪!$U:$U)")
    );
    assert_eq!(
        app.wb.sheets[0].formula_of(14, 3).as_deref(),
        Some("=XLOOKUP(C15,[1]货柜追踪!$C:$C,[1]货柜追踪!$U:$U)")
    );
    assert_eq!(
        app.wb.sheets[0].formula_of(3, 4).as_deref(),
        Some(format!("=XLOOKUP(C4,[{src_file}]货柜追踪!$C:$C,[{src_file}]货柜追踪!$U:$U)").as_str())
    );
    assert_eq!(app.wb.sheets[0].value(3, 3), Value::Text("已放行".into()));
    assert_eq!(app.wb.sheets[0].value(4, 3), Value::Text("在途".into()));
    assert_eq!(app.wb.sheets[0].value(3, 4), Value::Text("已放行".into()));

    // Mutate col U in source workbook -> report picks up new value from col U immediately on switch.
    crate::doc_io::tabs::switch_tab(&mut *app, 0);
    app.wb.sheets[0].set(3, 20, Cell { value: Value::Text("已提柜".into()), formula: None });
    app.doc_gen = app.doc_gen.wrapping_add(1);
    crate::doc_io::tabs::switch_tab(&mut *app, 1);
    drain_silent_recalc(&mut app);
    assert_eq!(app.wb.sheets[0].value(3, 3), Value::Text("已提柜".into()));

    // Roundtrip dependent report through `.xlsx` on disk.
    sheetcore::xlsx::save(&rep_path, &app.wb).expect("save report xlsx");
    let reopened = sheetcore::xlsx::load(&rep_path).expect("reopen report xlsx");
    assert_eq!(
        reopened.sheets[0].formula_of(3, 3).as_deref(),
        Some("=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$U:$U)")
    );
    assert_eq!(
        reopened.sheets[0].formula_of(14, 3).as_deref(),
        Some("=XLOOKUP(C15,[1]货柜追踪!$C:$C,[1]货柜追踪!$U:$U)")
    );
    assert_eq!(reopened.sheets[0].value(3, 3), Value::Text("已提柜".into()));
}

#[test]
fn cross_book_undo_redo_including_destructive_delete_and_cas_preservation() {
    use sheetcore::formula::ErrKind;
    use sheetcore::structural::Structural;
    use sheetcore::transform::CoordTransform;
    use sheetcore::tx::TxIntent;

    let env = crate::test_env::TestEnv::new("xlink-undo-redo-cas");
    let (mut app, _, _) = setup_container_tracking_tabs(&env, "货柜追踪.xlsx", false);

    // 1. Insert col in Tab 0 -> Undo -> Redo
    crate::doc_io::tabs::switch_tab(&mut *app, 0);
    app.execute_local_tx(
        TxIntent::Transform(CoordTransform::from_structural(
            0,
            &Structural::InsertCols { at: 5, n: 1 },
        )),
        Some("插入列".into()),
        (0, 0, 5),
    )
    .expect("insert col");
    assert!(crate::structural_ops::apply_undo(&mut *app, false));
    crate::doc_io::tabs::switch_tab(&mut *app, 1);
    drain_silent_recalc(&mut app);
    assert_eq!(
        app.wb.sheets[0].formula_of(3, 3).as_deref(),
        Some("=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$T:$T)")
    );
    assert_eq!(app.wb.sheets[0].value(3, 3), Value::Text("已放行".into()));

    crate::doc_io::tabs::switch_tab(&mut *app, 0);
    assert!(crate::structural_ops::apply_undo(&mut *app, true));
    crate::doc_io::tabs::switch_tab(&mut *app, 1);
    drain_silent_recalc(&mut app);
    assert_eq!(
        app.wb.sheets[0].formula_of(3, 3).as_deref(),
        Some("=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$U:$U)")
    );
    assert_eq!(app.wb.sheets[0].value(3, 3), Value::Text("已放行".into()));

    // 2. Destructive DeleteCols on col U (index 20) -> `#REF!` recalculates on switch -> Undo restores `$U:$U`!
    crate::doc_io::tabs::switch_tab(&mut *app, 0);
    app.execute_local_tx(
        TxIntent::Transform(CoordTransform::from_structural(
            0,
            &Structural::DeleteCols { at: 20, n: 1 },
        )),
        Some("删除列".into()),
        (0, 0, 20),
    )
    .expect("delete col U");
    crate::doc_io::tabs::switch_tab(&mut *app, 1);
    drain_silent_recalc(&mut app);
    assert_eq!(
        app.wb.sheets[0].formula_of(3, 3).as_deref(),
        Some("=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!#REF!)")
    );
    assert_eq!(app.wb.sheets[0].value(3, 3), Value::Error(ErrKind::Ref));

    crate::doc_io::tabs::switch_tab(&mut *app, 0);
    assert!(crate::structural_ops::apply_undo(&mut *app, false));
    crate::doc_io::tabs::switch_tab(&mut *app, 1);
    drain_silent_recalc(&mut app);
    assert_eq!(
        app.wb.sheets[0].formula_of(3, 3).as_deref(),
        Some("=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$U:$U)")
    );
    assert_eq!(app.wb.sheets[0].value(3, 3), Value::Text("已放行".into()));

    // 3. Independent edit in dependent workbook (A1 = 777 & D4 manually changed) survives source Undo (CAS).
    app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(777.0), formula: None });
    app.wb.sheets[0].set(
        3,
        3,
        Cell {
            value: Value::Empty,
            formula: Some("=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$Z:$Z)".into()),
        },
    );
    crate::doc_io::tabs::switch_tab(&mut *app, 0);
    assert!(crate::structural_ops::apply_undo(&mut *app, false));
    crate::doc_io::tabs::switch_tab(&mut *app, 1);
    drain_silent_recalc(&mut app);
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(777.0));
    assert_eq!(
        app.wb.sheets[0].formula_of(3, 3).as_deref(),
        Some("=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$Z:$Z)")
    );
    assert_eq!(
        app.wb.sheets[0].formula_of(4, 3).as_deref(),
        Some("=XLOOKUP(C5,[1]货柜追踪!$C:$C,[1]货柜追踪!$T:$T)")
    );
    assert_eq!(app.wb.sheets[0].value(4, 3), Value::Text("在途".into()));
}

#[test]
fn cross_book_sheet_rename_delete_permute_move_percent_encoded_and_tab_close_cleanup() {
    use sheetcore::refs::Axis;
    use sheetcore::transform::CoordTransform;
    use sheetcore::tx::{SheetTabIntent, TxIntent};

    let env = crate::test_env::TestEnv::new("xlink-sheet-permute-move-cleanup");
    // Use percent-encoded Chinese relative `target` with `abs = None` to exercise lexical percent-decoding!
    let (mut app, _, _) = setup_container_tracking_tabs(&env, "货柜追踪.xlsx", true);
    // Add single-cell external formula for drag-move verification
    app.wb.sheets[0].set(
        5,
        3,
        Cell {
            value: Value::Empty,
            formula: Some("=[1]货柜追踪!$T$4".into()),
        },
    );

    crate::doc_io::tabs::switch_tab(&mut *app, 0);
    // 1. Sheet rename with space -> auto-quoted qualifier + `link.sheets` sync + Undo
    app.execute_local_tx(
        TxIntent::SheetTab(SheetTabIntent::Rename {
            index: 0,
            name: "货柜 明细".into(),
        }),
        Some("重命名工作表".into()),
        (0, 0, 0),
    )
    .expect("rename source sheet");
    crate::doc_io::tabs::switch_tab(&mut *app, 1);
    drain_silent_recalc(&mut app);
    assert_eq!(app.wb.links[0].sheets, vec!["货柜 明细".to_string()]);
    assert_eq!(
        app.wb.sheets[0].formula_of(3, 3).as_deref(),
        Some("=XLOOKUP(C4,'[1]货柜 明细'!$C:$C,'[1]货柜 明细'!$T:$T)")
    );
    assert_eq!(app.wb.sheets[0].value(3, 3), Value::Text("已放行".into()));

    crate::doc_io::tabs::switch_tab(&mut *app, 0);
    assert!(crate::structural_ops::apply_undo(&mut *app, false));
    crate::doc_io::tabs::switch_tab(&mut *app, 1);
    drain_silent_recalc(&mut app);
    assert_eq!(app.wb.links[0].sheets, vec!["货柜追踪".to_string()]);
    assert_eq!(
        app.wb.sheets[0].formula_of(3, 3).as_deref(),
        Some("=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$T:$T)")
    );

    // 2. AxisPermute (drag column T -> column F) + Undo
    crate::doc_io::tabs::switch_tab(&mut *app, 0);
    app.execute_local_tx(
        TxIntent::Transform(
            CoordTransform::from_axis_permute(0, Axis::Col, 19, 1, 5).expect("permute"),
        ),
        Some("移动列".into()),
        (0, 0, 5),
    )
    .expect("permute col");
    crate::doc_io::tabs::switch_tab(&mut *app, 1);
    drain_silent_recalc(&mut app);
    assert_eq!(
        app.wb.sheets[0].formula_of(3, 3).as_deref(),
        Some("=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$F:$F)")
    );
    assert_eq!(app.wb.sheets[0].value(3, 3), Value::Text("已放行".into()));
    crate::doc_io::tabs::switch_tab(&mut *app, 0);
    assert!(crate::structural_ops::apply_undo(&mut *app, false));

    // 3. Drag-move single cell T4 -> U6 via `fill_ops::move_selection_with_history` + Undo
    app.sel = (3, 19);
    app.sel_end = (3, 19);
    assert!(crate::fill_ops::move_selection_with_history(&mut *app, 2, 1, true));
    crate::doc_io::tabs::switch_tab(&mut *app, 1);
    drain_silent_recalc(&mut app);
    assert_eq!(
        app.wb.sheets[0].formula_of(5, 3).as_deref(),
        Some("=[1]货柜追踪!$U$6")
    );
    assert_eq!(app.wb.sheets[0].value(5, 3), Value::Text("已放行".into()));
    crate::doc_io::tabs::switch_tab(&mut *app, 0);
    assert!(crate::structural_ops::apply_undo(&mut *app, false));
    crate::doc_io::tabs::switch_tab(&mut *app, 1);
    assert_eq!(
        app.wb.sheets[0].formula_of(5, 3).as_deref(),
        Some("=[1]货柜追踪!$T$4")
    );

    // 4. Delete source sheet -> `#REF!` -> Undo restores!
    crate::doc_io::tabs::switch_tab(&mut *app, 0);
    app.wb.sheets.push(sheetcore::model::Sheet::new("备用表"));
    app.execute_local_tx(
        TxIntent::SheetTab(SheetTabIntent::Delete { index: 0 }),
        Some("删除工作表".into()),
        (0, 0, 0),
    )
    .expect("delete source sheet");
    crate::doc_io::tabs::switch_tab(&mut *app, 1);
    drain_silent_recalc(&mut app);
    assert_eq!(
        app.wb.sheets[0].formula_of(3, 3).as_deref(),
        Some("=XLOOKUP(C4,#REF!,#REF!)")
    );
    crate::doc_io::tabs::switch_tab(&mut *app, 0);
    assert!(crate::structural_ops::apply_undo(&mut *app, false));
    crate::doc_io::tabs::switch_tab(&mut *app, 1);
    drain_silent_recalc(&mut app);
    assert_eq!(
        app.wb.sheets[0].formula_of(3, 3).as_deref(),
        Some("=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$T:$T)")
    );
    assert_eq!(app.wb.sheets[0].value(3, 3), Value::Text("已放行".into()));

    // 5. M9 resource cleanup: closing source tab purges `xlink_ref_history` entries completely.
    assert!(!app.app.xlink_ref_history.is_empty());
    app.force_close_tab(0);
    assert!(
        app.app.xlink_ref_history.is_empty(),
        "closing source workbook tab must release its xlink_ref_history"
    );
}

#[test]
fn cross_book_unsaved_binding_and_parked_collab_structural_propagation() {
    use sheetcore::structural::Structural;
    use sheetcore::transform::CoordTransform;
    use sheetcore::tx::TxIntent;

    let env = crate::test_env::TestEnv::new("xlink-unsaved-and-parked-collab");
    let mut app = crate::SheetApp::new_with_context(&egui::Context::default(), None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;

    // Tab 0: unsaved workbook (path = None)
    app.wb.path = None;
    app.wb.draft_title = Some("未保存货柜".into());
    app.wb.sheets[0].name = "货柜追踪".into();
    app.wb.sheets[0].set(3, 19, Cell { value: Value::Text("OK".into()), formula: None });
    let src_uid = app.doc_uid;

    // Tab 1: dependent report explicitly bound to unsaved Tab 0 via `xlink_tab_uids`
    app.open_in_new_tab(PathBuf::new());
    app.wb.path = Some(env.path("report.xlsx"));
    app.wb.links.push(ExternalBook {
        index: 1,
        target: "未保存货柜.xlsx".into(),
        sheets: vec!["货柜追踪".into()],
        ..Default::default()
    });
    app.app.xlink_tab_uids.insert((app.doc_uid, 1), src_uid);
    app.wb.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Empty,
            formula: Some("=[1]货柜追踪!$T$4".into()),
        },
    );

    // Simulate background parked-collab structural commit on Tab 0 while Tab 1 stays active!
    app.doc.calc.last_seen_coord_epoch = app.wb.coord_epoch();
    let prev_polling = app.workspace.polling_parked_collab;
    app.workspace.polling_parked_collab = true;
    let _ = app.with_parked_doc_shielded(0, |src_app| {
        src_app
            .execute_local_tx(
                TxIntent::Transform(CoordTransform::from_structural(
                    0,
                    &Structural::InsertCols { at: 5, n: 1 },
                )),
                Some("远端插列".into()),
                (0, 0, 5),
            )
            .expect("parked source insert col");
    });
    app.workspace.polling_parked_collab = prev_polling;

    assert_eq!(
        app.wb.sheets[0].formula_of(0, 0).as_deref(),
        Some("=[1]货柜追踪!$U$4"),
        "parked source structural edit must propagate to active foreground dependent tab"
    );
    assert_ne!(
        app.doc.calc.last_seen_coord_epoch,
        app.wb.coord_epoch(),
        "foreground dependent tab must have stale last_seen_coord_epoch so UI caches invalidate"
    );
    let synced = sync_xlinks_from_open_tabs(&mut *app, None);
    assert_eq!(synced.len(), 1);
    drain_silent_recalc(&mut app);
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Text("OK".into()));
}

#[cfg(test)]
fn start_collab_pair_for_xlink_test(
    wb: sheetcore::Workbook,
    title: &str,
) -> (Box<crate::SheetApp>, Box<crate::SheetApp>) {
    let (host_net, port) = crate::net::host_for_test(1, "Host", title, "pw");
    let host_ctx = egui::Context::default();
    let mut host = crate::SheetApp::new_with_context(&host_ctx, None);
    host.workspace.show_start = false;
    host.workspace.has_open_workbook = true;
    host.wb = wb.clone();
    let mut host_peer = sheetcore::sync::Peer::new(1);
    host_peer.seed_workbook(&host.wb);
    host_net.seed_snapshot(
        &host_peer,
        &host.wb,
        sheetcore::sync::Cursor {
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
    host.net = Some(host_net);
    host.doc.collab.peer = Some(host_peer);
    host.doc.collab.joined_doc = true;

    let guest_net = crate::net::join(
        2,
        "Guest".into(),
        title.into(),
        &format!("127.0.0.1:{port}"),
        "pw".into(),
    )
    .expect("guest join");
    let guest_ctx = egui::Context::default();
    let mut guest = crate::SheetApp::new_with_context(&guest_ctx, None);
    guest.workspace.show_start = false;
    guest.workspace.has_open_workbook = true;
    guest.wb = wb;
    guest.net = Some(guest_net);
    guest.doc.collab.peer = Some(sheetcore::sync::Peer::new(2));

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while (!guest.doc.collab.joined_doc || guest.doc.collab.in_snapshot)
        && std::time::Instant::now() < deadline
    {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(guest.doc.collab.joined_doc, "guest must finish joining room");
    (host, guest)
}

#[cfg(test)]
fn poll_pair_until(
    a: &mut crate::SheetApp,
    b: &mut crate::SheetApp,
    pred: impl Fn(&crate::SheetApp, &crate::SheetApp) -> bool,
) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(6);
    while std::time::Instant::now() < deadline {
        a.poll_net();
        b.poll_net();
        if pred(a, b) {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    a.poll_net();
    b.poll_net();
    pred(a, b)
}

#[test]
fn cross_book_collab_destructive_room_tx_undo_and_redo_recovers_ref_error() {
    let env = crate::test_env::TestEnv::new("xlink-collab-destructive-undo");
    let src_path = env.path("book_a.xlsx");
    let dep_path = env.path("book_b.xlsx");

    let mut wb_a = sheetcore::Workbook::new_blank();
    wb_a.path = Some(src_path.clone());
    wb_a.sheets[0].name = "Data".into();
    for r in 0..5u32 {
        wb_a.sheets[0].set(
            r,
            0,
            Cell {
                value: Value::Number(f64::from((r + 1) * 10)),
                formula: None,
            },
        );
    }

    let (mut host, mut guest) = start_collab_pair_for_xlink_test(wb_a, "book_a.xlsx");
    let src_uid = host.doc_uid;
    let (target, abs) = xlink_file_targets(Some(&dep_path), &src_path).unwrap();

    // Open dependent Book B in Tab 1 on Host.
    host.open_in_new_tab(PathBuf::new());
    host.wb.path = Some(dep_path.clone());
    host.wb.links.push(ExternalBook {
        index: 1,
        target,
        abs: Some(abs),
        sheets: vec!["Data".into()],
        ..Default::default()
    });
    host.app.xlink_tab_uids.insert((host.doc_uid, 1), src_uid);
    host.wb.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Empty,
            formula: Some("=[1]Data!A2".into()),
        },
    );
    host.wb.sheets[0].set(
        1,
        0,
        Cell {
            value: Value::Empty,
            formula: Some("=SUM([1]Data!A2:A4)".into()),
        },
    );
    // Return to Tab 0 (Book A Host).
    crate::doc_io::tabs::switch_tab(&mut *host, 0);

    let dep_formulas = |h: &crate::SheetApp| -> (Option<String>, Option<String>) {
        let crate::doc_session::TabSlot::Parked(doc) = &h.workspace.tabs[1] else {
            panic!("tab 1 must be parked Book B");
        };
        (
            doc.core.wb.sheets[0].formula_of(0, 0).map(str::to_owned),
            doc.core.wb.sheets[0].formula_of(1, 0).map(str::to_owned),
        )
    };

    // 1. Host destructive RoomTx: DeleteRows row 1 (A2) -> Book B turns to #REF!, then RoomTx Undo recovers!
    host.sel = (1, 0);
    host.sel_end = (1, 0);
    host.structural(sheetcore::structural::Structural::DeleteRows { at: 1, n: 1 });
    assert!(
        poll_pair_until(&mut host, &mut guest, |h, g| {
            h.wb.sheets[0].value(1, 0) == Value::Number(30.0)
                && g.wb.sheets[0].value(1, 0) == Value::Number(30.0)
                && dep_formulas(h).0.as_deref() == Some("=[1]Data!#REF!")
        }),
        "destructive AxisStructural DeleteRows must propagate #REF! to Book B, got {:?}",
        dep_formulas(&host)
    );
    assert_eq!(dep_formulas(&host).1.as_deref(), Some("=SUM([1]Data!A2:A3)"));

    // RoomTx Undo on Host -> Book B MUST recover `=[1]Data!A2` and `=SUM([1]Data!A2:A4)`!
    assert!(crate::structural_ops::apply_undo(&mut *host, false));
    assert!(
        poll_pair_until(&mut host, &mut guest, |h, g| {
            h.wb.sheets[0].value(1, 0) == Value::Number(20.0)
                && g.wb.sheets[0].value(1, 0) == Value::Number(20.0)
                && dep_formulas(h).0.as_deref() == Some("=[1]Data!A2")
        }),
        "RoomTx Undo of DeleteRows must recover Book B from #REF!, got {:?}",
        dep_formulas(&host)
    );
    assert_eq!(dep_formulas(&host).1.as_deref(), Some("=SUM([1]Data!A2:A4)"));

    // RoomTx Redo on Host -> Book B returns to #REF! cleanly.
    assert!(crate::structural_ops::apply_undo(&mut *host, true));
    assert!(
        poll_pair_until(&mut host, &mut guest, |h, g| {
            h.wb.sheets[0].value(1, 0) == Value::Number(30.0)
                && g.wb.sheets[0].value(1, 0) == Value::Number(30.0)
                && dep_formulas(h).0.as_deref() == Some("=[1]Data!#REF!")
        }),
        "RoomTx Redo of DeleteRows must re-apply #REF! to Book B, got {:?}",
        dep_formulas(&host)
    );
    // Undo back to baseline.
    assert!(crate::structural_ops::apply_undo(&mut *host, false));
    assert!(poll_pair_until(&mut host, &mut guest, |h, g| {
        h.wb.sheets[0].value(1, 0) == Value::Number(20.0)
            && g.wb.sheets[0].value(1, 0) == Value::Number(20.0)
            && dep_formulas(h).0.as_deref() == Some("=[1]Data!A2")
    }));

    // 2. Remote Guest destructive RoomTx: DeleteRows row 1 -> Host's Book B turns to #REF!,
    //    then Guest Undo -> Host's Book B ALSO recovers cleanly via RoomTx(tx_id) history!
    guest.sel = (1, 0);
    guest.sel_end = (1, 0);
    guest.structural(sheetcore::structural::Structural::DeleteRows { at: 1, n: 1 });
    assert!(
        poll_pair_until(&mut host, &mut guest, |h, g| {
            h.wb.sheets[0].value(1, 0) == Value::Number(30.0)
                && g.wb.sheets[0].value(1, 0) == Value::Number(30.0)
                && dep_formulas(h).0.as_deref() == Some("=[1]Data!#REF!")
        }),
        "remote Guest destructive DeleteRows must propagate #REF! to Host's Book B"
    );
    assert!(crate::structural_ops::apply_undo(&mut *guest, false));
    assert!(
        poll_pair_until(&mut host, &mut guest, |h, g| {
            h.wb.sheets[0].value(1, 0) == Value::Number(20.0)
                && g.wb.sheets[0].value(1, 0) == Value::Number(20.0)
                && dep_formulas(h).0.as_deref() == Some("=[1]Data!A2")
        }),
        "remote Guest RoomTx Undo must recover Host's Book B from #REF!, got {:?}",
        dep_formulas(&host)
    );

    // 3. Destructive CellShift (Delete cells shift up on A2) -> #REF!, Undo recovers, Redo re-applies.
    host.sel = (1, 0);
    host.sel_end = (1, 0);
    host.shift_cells(false, false);
    assert!(
        poll_pair_until(&mut host, &mut guest, |h, g| {
            h.wb.sheets[0].value(1, 0) == Value::Number(30.0)
                && g.wb.sheets[0].value(1, 0) == Value::Number(30.0)
                && dep_formulas(h).0.as_deref() == Some("=[1]Data!#REF!")
        }),
        "destructive CellShift must propagate #REF! to Book B, got {:?}",
        dep_formulas(&host)
    );
    assert!(crate::structural_ops::apply_undo(&mut *host, false));
    assert!(
        poll_pair_until(&mut host, &mut guest, |h, g| {
            h.wb.sheets[0].value(1, 0) == Value::Number(20.0)
                && g.wb.sheets[0].value(1, 0) == Value::Number(20.0)
                && dep_formulas(h).0.as_deref() == Some("=[1]Data!A2")
        }),
        "CellShift RoomTx Undo must recover Book B from #REF!, got {:?}",
        dep_formulas(&host)
    );
    if let Some(n) = host.net.take() { n.shutdown(); }
    if let Some(n) = guest.net.take() { n.shutdown(); }
}

#[test]
fn cross_book_collab_cut_paste_and_drag_move_propagate_forward_undo_redo() {
    let env = crate::test_env::TestEnv::new("xlink-collab-cut-drag-move");
    let src_path = env.path("source_move.xlsx");
    let dep_host_path = env.path("dep_host.xlsx");
    let dep_guest_path = env.path("dep_guest.xlsx");

    let mut wb_a = sheetcore::Workbook::new_blank();
    wb_a.path = Some(src_path.clone());
    wb_a.sheets[0].name = "Sheet1".into();
    wb_a.sheets[0].set(1, 0, Cell { value: Value::Number(100.0), formula: None });
    wb_a.sheets[0].set(1, 1, Cell { value: Value::Number(200.0), formula: None });

    let (mut host, mut guest) = start_collab_pair_for_xlink_test(wb_a, "source_move.xlsx");

    // Attach a parked Book B tab to BOTH Host AND Guest!
    for (peer_app, dep_path) in [(&mut host, &dep_host_path), (&mut guest, &dep_guest_path)] {
        let src_uid = peer_app.doc_uid;
        let (target, abs) = xlink_file_targets(Some(dep_path), &src_path).unwrap();
        peer_app.open_in_new_tab(PathBuf::new());
        peer_app.wb.path = Some(dep_path.clone());
        peer_app.wb.links.push(ExternalBook {
            index: 1,
            target,
            abs: Some(abs),
            sheets: vec!["Sheet1".into()],
            ..Default::default()
        });
        peer_app.app.xlink_tab_uids.insert((peer_app.doc_uid, 1), src_uid);
        peer_app.wb.sheets[0].set(
            0,
            0,
            Cell { value: Value::Empty, formula: Some("=[1]Sheet1!A2".into()) },
        );
        peer_app.wb.sheets[0].set(
            1,
            0,
            Cell { value: Value::Empty, formula: Some("=SUM([1]Sheet1!A2:B2)".into()) },
        );
        crate::doc_io::tabs::switch_tab(&mut **peer_app, 0);
    }

    let dep_f = |app: &crate::SheetApp| -> (Option<String>, Option<String>) {
        let crate::doc_session::TabSlot::Parked(doc) = &app.workspace.tabs[1] else {
            panic!("tab 1 must be parked Book B");
        };
        (
            doc.core.wb.sheets[0].formula_of(0, 0).map(str::to_owned),
            doc.core.wb.sheets[0].formula_of(1, 0).map(str::to_owned),
        )
    };

    // 1. Collab Cut-Paste on Host: move A2:B2 -> D5:E5 (dr=3, dc=3)
    let ctx = egui::Context::default();
    host.sel = (1, 0);
    host.sel_end = (1, 1);
    host.clip_copy(true, &ctx);
    host.sel = (4, 3);
    host.sel_end = (4, 3);
    host.clip_paste(false, None);
    assert!(
        poll_pair_until(&mut host, &mut guest, |h, g| {
            h.wb.sheets[0].value(4, 3) == Value::Number(100.0)
                && g.wb.sheets[0].value(4, 3) == Value::Number(100.0)
                && dep_f(h) == (Some("=[1]Sheet1!D5".into()), Some("=SUM([1]Sheet1!D5:E5)".into()))
                && dep_f(g) == (Some("=[1]Sheet1!D5".into()), Some("=SUM([1]Sheet1!D5:E5)".into()))
        }),
        "collab cut-paste must shift Book B on BOTH Host and Guest: host={:?}, guest={:?}",
        dep_f(&host),
        dep_f(&guest)
    );

    // Undo collab cut-paste on Host -> BOTH Host and Guest Book B revert to A2:B2
    assert!(crate::structural_ops::apply_undo(&mut *host, false));
    assert!(
        poll_pair_until(&mut host, &mut guest, |h, g| {
            h.wb.sheets[0].value(1, 0) == Value::Number(100.0)
                && g.wb.sheets[0].value(1, 0) == Value::Number(100.0)
                && dep_f(h) == (Some("=[1]Sheet1!A2".into()), Some("=SUM([1]Sheet1!A2:B2)".into()))
                && dep_f(g) == (Some("=[1]Sheet1!A2".into()), Some("=SUM([1]Sheet1!A2:B2)".into()))
        }),
        "collab cut-paste Undo must revert Book B on BOTH Host and Guest: host={:?}, guest={:?}",
        dep_f(&host),
        dep_f(&guest)
    );

    // Redo collab cut-paste on Host -> BOTH Host and Guest Book B shift back to D5:E5
    assert!(crate::structural_ops::apply_undo(&mut *host, true));
    assert!(
        poll_pair_until(&mut host, &mut guest, |h, g| {
            h.wb.sheets[0].value(4, 3) == Value::Number(100.0)
                && g.wb.sheets[0].value(4, 3) == Value::Number(100.0)
                && dep_f(h) == (Some("=[1]Sheet1!D5".into()), Some("=SUM([1]Sheet1!D5:E5)".into()))
                && dep_f(g) == (Some("=[1]Sheet1!D5".into()), Some("=SUM([1]Sheet1!D5:E5)".into()))
        }),
        "collab cut-paste Redo must shift Book B back to D5:E5: host={:?}, guest={:?}",
        dep_f(&host),
        dep_f(&guest)
    );
    // Undo back to A2:B2 before drag test.
    assert!(crate::structural_ops::apply_undo(&mut *host, false));
    assert!(poll_pair_until(&mut host, &mut guest, |h, g| {
        h.wb.sheets[0].value(1, 0) == Value::Number(100.0)
            && g.wb.sheets[0].value(1, 0) == Value::Number(100.0)
            && dep_f(h).0.as_deref() == Some("=[1]Sheet1!A2")
            && dep_f(g).0.as_deref() == Some("=[1]Sheet1!A2")
    }));

    // 2. Collab Drag-Move on Guest: move A2:B2 -> C4:D4 (dr=2, dc=2)
    guest.sel = (1, 0);
    guest.sel_end = (1, 1);
    crate::fill_ops::move_selection_by(&mut *guest, 2, 2);
    assert!(
        poll_pair_until(&mut host, &mut guest, |h, g| {
            h.wb.sheets[0].value(3, 2) == Value::Number(100.0)
                && g.wb.sheets[0].value(3, 2) == Value::Number(100.0)
                && dep_f(h) == (Some("=[1]Sheet1!C4".into()), Some("=SUM([1]Sheet1!C4:D4)".into()))
                && dep_f(g) == (Some("=[1]Sheet1!C4".into()), Some("=SUM([1]Sheet1!C4:D4)".into()))
        }),
        "collab drag-move must shift Book B on BOTH Host and Guest: host={:?}, guest={:?}",
        dep_f(&host),
        dep_f(&guest)
    );
    // Guest Undo drag-move -> BOTH revert to A2:B2
    assert!(crate::structural_ops::apply_undo(&mut *guest, false));
    assert!(
        poll_pair_until(&mut host, &mut guest, |h, g| {
            h.wb.sheets[0].value(1, 0) == Value::Number(100.0)
                && g.wb.sheets[0].value(1, 0) == Value::Number(100.0)
                && dep_f(h) == (Some("=[1]Sheet1!A2".into()), Some("=SUM([1]Sheet1!A2:B2)".into()))
                && dep_f(g) == (Some("=[1]Sheet1!A2".into()), Some("=SUM([1]Sheet1!A2:B2)".into()))
        }),
        "collab drag-move Undo must revert Book B on BOTH Host and Guest: host={:?}, guest={:?}",
        dep_f(&host),
        dep_f(&guest)
    );
    // Guest Redo drag-move -> BOTH shift back to C4:D4
    assert!(crate::structural_ops::apply_undo(&mut *guest, true));
    assert!(
        poll_pair_until(&mut host, &mut guest, |h, g| {
            h.wb.sheets[0].value(3, 2) == Value::Number(100.0)
                && g.wb.sheets[0].value(3, 2) == Value::Number(100.0)
                && dep_f(h) == (Some("=[1]Sheet1!C4".into()), Some("=SUM([1]Sheet1!C4:D4)".into()))
                && dep_f(g) == (Some("=[1]Sheet1!C4".into()), Some("=SUM([1]Sheet1!C4:D4)".into()))
        }),
        "collab drag-move Redo must shift Book B back to C4:D4: host={:?}, guest={:?}",
        dep_f(&host),
        dep_f(&guest)
    );
    if let Some(n) = host.net.take() { n.shutdown(); }
    if let Some(n) = guest.net.take() { n.shutdown(); }
}

#[test]
fn cross_book_collab_book_b_protection_external_links_and_non_cell_sync() {
    use sheetcore::structural::Structural;
    use sheetcore::transform::CoordTransform;
    use sheetcore::tx::{SheetTabIntent, TxIntent};

    let env = crate::test_env::TestEnv::new("xlink-collab-book-b-prot-sync");
    let src_path = env.path("book_a_src.xlsx");
    let dep_path = env.path("book_b_room.xlsx");

    let (target, abs) = xlink_file_targets(Some(&dep_path), &src_path).unwrap();
    let mut wb_b = sheetcore::Workbook::new_blank();
    wb_b.path = Some(dep_path.clone());
    wb_b.links.push(ExternalBook {
        index: 1,
        target,
        abs: Some(abs),
        sheets: vec!["Sheet1".into()],
        ..Default::default()
    });
    wb_b.sheets[0].set(
        0,
        0,
        Cell { value: Value::Empty, formula: Some("=[1]Sheet1!A2".into()) },
    );
    wb_b.names.push(("ExtVal".into(), None, "[1]Sheet1!$A$2".into()));
    wb_b.sheets[0].cf.dxfs.push(sheetcore::cf::Dxf::default());
    wb_b.sheets[0].cf.blocks.push(sheetcore::cf::CfBlock {
        ranges: vec![(0, 0, 0, 0)],
        pivot: false,
        rules: vec![sheetcore::cf::CfRule {
            priority: 1,
            stop: false,
            kind: sheetcore::cf::CfKind::Expr {
                formula: "=[1]Sheet1!A2>0".into(),
                dxf: 0,
            },
        }],
    });
    // Start Book B protected (locked cells + format_cells=false).
    wb_b.sheets[0].protection = Some(sheetcore::protection::SheetProtection {
        algorithm: String::new(),
        hash: String::new(),
        salt: String::new(),
        spin: 0,
        legacy: None,
        sheet: true,
        objects: true,
        scenarios: true,
        perms: sheetcore::protection::ProtPerms::select_only(),
    });

    // Book B is a collaborative room (Host + Guest).
    let (mut dep_host, mut dep_guest) = start_collab_pair_for_xlink_test(wb_b, "book_b_room.xlsx");
    let dep_host_uid = dep_host.doc_uid;

    // Open Book A as a second tab (Tab 1) in dep_host's window and bind Book B's link to Book A.
    dep_host.open_in_new_tab(PathBuf::new());
    dep_host.wb.path = Some(src_path.clone());
    dep_host.wb.sheets[0].name = "Sheet1".into();
    dep_host.wb.sheets[0].set(1, 0, Cell { value: Value::Number(42.0), formula: None });
    let src_uid = dep_host.doc_uid;
    dep_host.app.xlink_tab_uids.insert((dep_host_uid, 1), src_uid);

    // Helper to poll Book B parked tab on dep_host together with dep_guest.
    let poll_book_b = |h: &mut crate::SheetApp, g: &mut crate::SheetApp| {
        let _ = h.with_parked_doc_shielded(0, |b_app| b_app.poll_net());
        g.poll_net();
    };
    let book_b_host_state = |h: &crate::SheetApp| -> (Option<String>, Vec<String>, String, String) {
        let crate::doc_session::TabSlot::Parked(doc) = &h.workspace.tabs[0] else {
            panic!("tab 0 must be parked Book B Host");
        };
        let cell_f = doc.core.wb.sheets[0].formula_of(0, 0).map(str::to_owned);
        let link_sheets = doc.core.wb.links[0].sheets.clone();
        let name_f = doc.core.wb.names[0].2.clone();
        let cf_f = match &doc.core.wb.sheets[0].cf.blocks[0].rules[0].kind {
            sheetcore::cf::CfKind::Expr { formula, .. } => formula.clone(),
            _ => String::new(),
        };
        (cell_f, link_sheets, name_f, cf_f)
    };
    let book_b_guest_state = |g: &crate::SheetApp| -> (Option<String>, Vec<String>, String, String) {
        let cell_f = g.wb.sheets[0].formula_of(0, 0).map(str::to_owned);
        let link_sheets = g.wb.links[0].sheets.clone();
        let name_f = g.wb.names[0].2.clone();
        let cf_f = match &g.wb.sheets[0].cf.blocks[0].rules[0].kind {
            sheetcore::cf::CfKind::Expr { formula, .. } => formula.clone(),
            _ => String::new(),
        };
        (cell_f, link_sheets, name_f, cf_f)
    };

    // 1. Protected Book B MUST reject cross-book ref shift cleanly (zero mutation, zero Host/Guest split-brain).
    dep_host
        .execute_local_tx(
            TxIntent::Transform(CoordTransform::from_structural(
                0,
                &Structural::InsertRows { at: 0, n: 1 },
            )),
            Some("插入行".into()),
            (0, 0, 0),
        )
        .expect("book A insert row");
    for _ in 0..20 {
        poll_book_b(&mut dep_host, &mut dep_guest);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let expected_unmodified = (
        Some("=[1]Sheet1!A2".to_string()),
        vec!["Sheet1".to_string()],
        "[1]Sheet1!$A$2".to_string(),
        "=[1]Sheet1!A2>0".to_string(),
    );
    assert_eq!(
        book_b_host_state(&dep_host),
        expected_unmodified,
        "protected Book B Host must roll back cleanly without mutating formulas/CF/names"
    );
    assert_eq!(
        book_b_guest_state(&dep_guest),
        expected_unmodified,
        "protected Book B Guest must stay identical to Host (no split-brain)"
    );
    // Undo Book A insert so Sheet1!A2 is back to baseline.
    assert!(crate::structural_ops::apply_undo(&mut *dep_host, false));

    // 2. Unprotect Book B on Host & Guest, then test RenameSheet -> ExternalLinks + Cell + CF + Name sync!
    let _ = dep_host.with_parked_doc_shielded(0, |b_app| {
        b_app.wb.sheets[0].protection = None;
    });
    dep_guest.wb.sheets[0].protection = None;

    dep_host
        .execute_local_tx(
            TxIntent::SheetTab(SheetTabIntent::Rename {
                index: 0,
                name: "DataNew".into(),
            }),
            Some("重命名工作表".into()),
            (0, 0, 0),
        )
        .expect("book A rename sheet");
    let expected_renamed = (
        Some("=[1]DataNew!A2".to_string()),
        vec!["DataNew".to_string()],
        "[1]DataNew!$A$2".to_string(),
        "=[1]DataNew!A2>0".to_string(),
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(6);
    while std::time::Instant::now() < deadline {
        poll_book_b(&mut dep_host, &mut dep_guest);
        if book_b_host_state(&dep_host) == expected_renamed
            && book_b_guest_state(&dep_guest) == expected_renamed
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(
        book_b_host_state(&dep_host),
        expected_renamed,
        "Book B Host must converge on renamed cell, ExternalLinks, DefinedName, and CF"
    );
    assert_eq!(
        book_b_guest_state(&dep_guest),
        expected_renamed,
        "Book B Guest must converge on renamed cell, ExternalLinks, DefinedName, and CF"
    );

    // 3. Book A InsertRows -> Book B Host & Guest converge on cell + DefinedName + CF,
    //    then Book A Undo -> BOTH Host & Guest cleanly revert!
    dep_host
        .execute_local_tx(
            TxIntent::Transform(CoordTransform::from_structural(
                0,
                &Structural::InsertRows { at: 0, n: 1 },
            )),
            Some("插入行".into()),
            (0, 0, 0),
        )
        .expect("book A insert row 2");
    let expected_shifted = (
        Some("=[1]DataNew!A3".to_string()),
        vec!["DataNew".to_string()],
        "[1]DataNew!$A$3".to_string(),
        "=[1]DataNew!A3>0".to_string(),
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(6);
    while std::time::Instant::now() < deadline {
        poll_book_b(&mut dep_host, &mut dep_guest);
        if book_b_host_state(&dep_host) == expected_shifted
            && book_b_guest_state(&dep_guest) == expected_shifted
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(book_b_host_state(&dep_host), expected_shifted);
    assert_eq!(book_b_guest_state(&dep_guest), expected_shifted);

    assert!(crate::structural_ops::apply_undo(&mut *dep_host, false));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(6);
    while std::time::Instant::now() < deadline {
        poll_book_b(&mut dep_host, &mut dep_guest);
        if book_b_host_state(&dep_host) == expected_renamed
            && book_b_guest_state(&dep_guest) == expected_renamed
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(
        book_b_host_state(&dep_host),
        expected_renamed,
        "Book B Host must revert cell + DefinedName + CF on Book A Undo"
    );
    assert_eq!(
        book_b_guest_state(&dep_guest),
        expected_renamed,
        "Book B Guest must revert cell + DefinedName + CF on Book A Undo"
    );
    let _ = dep_host.with_parked_doc_shielded(0, |b_app| {
        if let Some(n) = b_app.net.take() { n.shutdown(); }
    });
    if let Some(n) = dep_guest.net.take() { n.shutdown(); }
}

#[test]
fn biff8_offline_links_block_open_tab_sync_watch_refresh_and_cross_tab_prop_until_save_as_xlsx() {
    use sheetcore::tx::{SheetTabIntent, TxIntent};

    let env = crate::test_env::TestEnv::new("biff8-offline-xlinks-guards");
    let main_xls = env.path("货柜跟踪表.xls");
    let sibling_xls = env.path("汇总附表.xls");

    let ctx = egui::Context::default();
    let mut app = crate::SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;

    // Tab 0: retained BIFF8 `.xls` workbook with embedded CRN link cache.
    app.wb.path = Some(main_xls.clone());
    app.wb.biff8_source = Some([0x5A; 32]);
    let mut initial_cache = sheetcore::xlinks::ExternalCache::new();
    initial_cache.insert((0, 0, 0), Value::Number(42.0));
    app.wb.links.push(ExternalBook {
        index: 1,
        part: String::new(),
        target: "汇总附表.xls".into(),
        abs: None,
        sheets: vec!["按客户".into(), "按供应商".into()],
        defined_names: Vec::new(),
        cache: initial_cache,
        refreshed: false,
    });
    app.wb.sheets[0].set(
        0,
        0,
        Cell {
            formula: Some("=[1]按客户!A1".into()),
            value: Value::Number(42.0),
        },
    );
    let initial_links = app.wb.links.clone();

    // Tab 1: same-named sibling workbook open in the same window with a different value and sheet list.
    app.open_in_new_tab(PathBuf::new());
    app.wb.path = Some(sibling_xls.clone());
    app.wb.sheets[0].name = "按客户".into();
    app.wb.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Number(999.0),
            formula: None,
        },
    );

    // 1) Renaming a sheet in Tab 1 must NOT propagate into parked retained BIFF8 Tab 0!
    app.execute_local_tx(
        TxIntent::SheetTab(SheetTabIntent::Rename {
            index: 0,
            name: "按客户_改名".into(),
        }),
        Some("重命名工作表".into()),
        (0, 0, 0),
    )
    .expect("rename sibling sheet");
    {
        let crate::doc_session::TabSlot::Parked(doc0) = &app.workspace.tabs[0] else {
            panic!("tab 0 must be parked");
        };
        assert_eq!(doc0.core.wb.links, initial_links, "parked BIFF8 links must stay untouched");
        assert_eq!(
            doc0.core.wb.sheets[0].formula_of(0, 0),
            Some("=[1]按客户!A1"),
            "parked BIFF8 formula must not be rewritten by open sibling sheet rename"
        );
    }
    // Revert sibling sheet name back to "按客户" so later Save As `.xlsx` test matches it cleanly.
    app.execute_local_tx(
        TxIntent::SheetTab(SheetTabIntent::Rename {
            index: 0,
            name: "按客户".into(),
        }),
        Some("恢复工作表名".into()),
        (0, 0, 0),
    )
    .expect("restore sibling sheet name");

    // 2) Switch back to Tab 0 (retained BIFF8 `.xls`): switch_tab calls sync_xlinks_from_open_tabs;
    //    `wb.links` must remain bit-for-bit identical.
    app.switch_tab(0);
    assert_eq!(app.wb.links, initial_links);
    assert!(sync_xlinks_from_open_tabs_inline(&mut *app).is_empty());
    assert!(sync_xlinks_from_open_tabs(&mut *app, Some(&ctx)).is_empty());
    assert_eq!(app.wb.links, initial_links);

    // 3) Re-editing an existing external formula must NOT fill `abs` / mutate `target` on BIFF8.
    let added = register_external_books_for_formula(&mut *app, "=[汇总附表.xls]按客户!A1+1");
    assert_eq!(added, 0);
    assert_eq!(app.wb.links, initial_links);
    sync_external_links_after_formula_write(&mut *app);
    assert!(app.app.xlink_bg_rx.is_none());
    assert_eq!(app.wb.links, initial_links);

    // 4) Manual refresh must refuse cleanly without mutating links or spawning a watch.
    request_refresh(&mut *app, &ctx, None);
    assert!(app.app.xlink_bg_rx.is_none());
    assert_eq!(app.wb.links, initial_links);
    assert!(
        app.status.contains(".xlsx"),
        "expected Save As .xlsx status hint on manual BIFF8 refresh, got: {}",
        app.status
    );

    // 5) Persistent background polling must stay idle (0 watches) and keep links untouched.
    app.app.xlink_last_check = None;
    poll_auto_xlinks(&mut *app, &ctx);
    assert!(app.app.xlink_bg_rx.is_none());
    assert_eq!(app.wb.links, initial_links);

    // 6) Once saved as `.xlsx` (`biff8_source = None`), open-tab live sync resumes normally!
    app.wb.biff8_source = None;
    app.wb.path = Some(env.path("货柜跟踪表.xlsx"));
    let synced = sync_xlinks_from_open_tabs(&mut *app, Some(&ctx));
    assert_eq!(synced.len(), 1, "after Save As .xlsx, open-tab link sync must resume");
    assert_eq!(app.wb.links[0].cache.get(&(0, 0, 0)), Some(&Value::Number(999.0)));
    assert!(app.wb.links[0].refreshed);
}

#[test]
fn links_are_only_kept_twice_for_a_room() {
    let _env = crate::test_env::TestEnv::new("xlinks-no-second-handle");
    let ctx = egui::Context::default();
    let mut app = crate::SheetApp::new_with_context(&ctx, None);
    app.wb.links.push(sheetcore::xlinks::ExternalBook {
        index: 1,
        target: "src.xlsx".into(),
        cache: sheetcore::xlinks::ExternalCache::from_map([((0, 0, 0), Value::Number(1.0))].into()),
        ..Default::default()
    });
    // A second handle makes the next write copy every linked value.
    assert!(links_before_change(&*app).is_none());
    app.net = Some(crate::net::host_for_test(1, "H", "doc", "links").0);
    let before = links_before_change(&*app).expect("a room needs the earlier links");
    assert_eq!(before.0, app.wb.links);
}

#[test]
fn two_picked_sources_keep_independent_identity_when_display_names_match() {
    let env = crate::test_env::TestEnv::new("duplicate-pick");
    env.sc("SC_AUTO_SHARE", "0");
    for kind in ["different", "same", "existing", "unsaved"] {
        for reverse in [false, true] {
            let ctx = egui::Context::default();
            let mut a = crate::SheetApp::new_with_context(&ctx, None);
            a.workspace.show_start = false;
            a.workspace.has_open_workbook = true;
            a.app.autosave = false;
            a.doc.collab.auto_share = false;
            let path = env.path(&format!("summary-{kind}-{reverse}.xlsx"));
            a.wb.path = Some(path.clone());
            for i in 1..=2 {
                a.open_in_new_tab(PathBuf::new());
                let v = if i == 1 { 11. } else { 22. };
                a.wb.sheets[0].set(
                    0,
                    0,
                    Cell {
                        value: Value::Number(v),
                        formula: None,
                    },
                );
                if kind == "unsaved" {
                    a.wb.dirty = true;
                    continue;
                }
                let folder = env.path(&format!("src-{kind}-{reverse}-{i}"));
                std::fs::create_dir_all(&folder).unwrap();
                let src = folder.join(if i == 1 || kind != "different" {
                    "预算.xlsx"
                } else {
                    "第二.xlsx"
                });
                sheetcore::xlsx::save_atomic(&src, &a.wb).unwrap();
                a.wb = sheetcore::xlsx::load(&src).unwrap();
            }
            a.switch_tab(0);
            let depth = a.undo.depth();
            let origin = a.doc_uid;
            let input = |a: &mut crate::SheetApp| {
                a.sel = (0, 0);
                a.sel_end = a.sel;
                a.begin_edit(Some("=".into()));
                let order = if reverse { [2, 1] } else { [1, 2] };
                a.switch_tab_for_ref(order[0]);
                assert!(!a.insert_pick_reference(0, 0).is_empty());
                a.clear_formula_pick_state();
                // 唯一人工输入是中间的 +。两次选取均走实际引用插入处理器。
                let edit = a.editing.as_mut().unwrap();
                edit.buf.push('+');
                edit.caret = edit.buf.chars().count();
                edit.caret_override = Some(edit.caret);
                a.switch_tab_for_ref(order[1]);
                assert!(!a.insert_pick_reference(0, 0).is_empty());
            };
            input(&mut a);
            a.cancel_edit();
            assert_eq!(a.doc_uid, origin);
            assert_eq!(a.undo.depth(), depth);
            assert!(a.wb.links.is_empty());
            assert_eq!(a.wb.sheet(0).value(0, 0), Value::Empty);
            if kind == "existing" {
                // First commit one token. In an F2 draft its label is still
                // unique. A second pick must not retarget the existing token.
                let first = if reverse { 2 } else { 1 };
                a.begin_edit(Some("=".into()));
                a.switch_tab_for_ref(first);
                assert!(!a.insert_pick_reference(0, 0).is_empty());
                assert!(a.commit_edit(None));
                drain_silent_recalc(&mut a);
                assert_eq!(a.wb.links.len(), 1);
                assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number(11. * first as f64));
                a.begin_edit(None);
                let edit = a.editing.as_mut().unwrap();
                assert!(edit.buf.contains("预算.xlsx"), "{}", edit.buf);
                edit.buf.push('+');
                edit.caret = edit.buf.chars().count();
                edit.caret_override = Some(edit.caret);
                a.switch_tab_for_ref(3 - first);
                assert!(!a.insert_pick_reference(0, 0).is_empty());
            } else {
                input(&mut a);
            }
            assert!(a.commit_edit(None), "{}", a.status);
            drain_silent_recalc(&mut a);
            assert_eq!(a.doc_uid, origin);
            assert_eq!(
                a.undo.depth().0,
                depth.0 + 1 + usize::from(kind == "existing")
            );
            let verify = |w: &sheetcore::Workbook| {
                assert_eq!(w.links.len(), 2);
                let t = w.sheet(0).formula_of(0, 0).unwrap();
                assert!(t.contains("[1]") && t.contains("[2]"), "{t}");
                assert_eq!(w.sheet(0).value(0, 0), Value::Number(33.));
                if kind != "unsaved" {
                    for i in 1..=2 {
                        let marker = format!("src-{kind}-{reverse}-{i}");
                        let link = w.links.iter().find(|b| b.target.contains(&marker)).unwrap();
                        assert_eq!(
                            link.cache.get(&(0, 0, 0)),
                            Some(&Value::Number(11. * i as f64))
                        );
                    }
                }
            };
            verify(&a.wb);
            if kind != "unsaved" {
                sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
                let mut read = sheetcore::xlsx::load(&path).unwrap();
                verify(&read);
                sheetcore::formula::recalc_all_force(&mut read);
                verify(&read);
            }
        }
    }
}

fn draft_with_source_tabs(
    env: &crate::test_env::TestEnv, saved: bool, first_committed: bool,
) -> Box<crate::SheetApp> {
    let mut app = crate::SheetApp::new_with_context(&egui::Context::default(), None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.app.autosave = false;
    app.doc.collab.auto_share = false;
    let owner = env.path("summary.xlsx");
    if first_committed {
        app.wb.path = Some(owner);
    } else {
        sheetcore::xlsx::save_atomic(&owner, &app.wb).unwrap();
        app.wb = sheetcore::xlsx::load(&owner).unwrap();
    }
    for (i, value) in ["11", "22"].into_iter().enumerate() {
        app.open_in_new_tab(PathBuf::new());
        crate::audit_history_tests::type_in(&mut app, 1, 0, "777");
        crate::audit_history_tests::type_in(&mut app, 0, 0, value);
        drain_silent_recalc(&mut app);
        if saved || i == 0 {
            let folder = env.path(&format!("src{i}"));
            std::fs::create_dir_all(&folder).unwrap();
            let src = folder.join("预算.xlsx");
            sheetcore::xlsx::save_atomic(&src, &app.wb).unwrap();
            app.wb = sheetcore::xlsx::load(&src).unwrap();
        }
    }
    app.switch_tab(0);
    app.begin_edit(Some("=".into()));
    app.switch_tab_for_ref(1);
    assert!(!app.insert_pick_reference(0, 0).is_empty());
    if first_committed {
        assert!(app.commit_edit(None));
        drain_silent_recalc(&mut app);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(11.));
        assert_eq!(app.wb.links.len(), 1);
        app.begin_edit(None);
    } else {
        app.clear_formula_pick_state();
    }
    let edit = app.editing.as_mut().unwrap();
    edit.buf.push('+');
    edit.caret = edit.buf.chars().count();
    edit.caret_override = Some(edit.caret);
    app.switch_tab_for_ref(2);
    assert!(!app.insert_pick_reference(0, 0).is_empty());
    app
}

#[test]
fn closing_second_same_named_source_during_pick_uses_its_file_and_only_the_picked_cache() {
    let env = crate::test_env::TestEnv::new("pick-closed-same");
    env.sc("SC_AUTO_SHARE", "0");
    for close in [false, true] {
        let mut app = draft_with_source_tabs(&env, true, true);
        let draft = app.editing.as_ref().unwrap().buf.clone();
        assert!(draft.contains("预算.xlsx (2)"), "{draft}");
        if close {
            app.request_close_tab(2);
            assert_eq!(app.workspace.active_tab, 0);
            assert_eq!(app.workspace.tabs.len(), 2);
            assert_eq!(app.editing.as_ref().unwrap().buf, draft);
            assert_eq!(app.wb.links.len(), 1);
        }
        assert!(app.commit_edit(None), "{}", app.status);
        drain_silent_recalc(&mut app);
        let verify = |wb: &sheetcore::Workbook| {
            let f = wb.sheet(0).formula_of(0, 0).unwrap();
            let value = wb.sheet(0).value(0, 0);
            let targets: Vec<_> = wb.links.iter().map(|b| &b.target).collect();
            eprintln!("closed={close} formula={f} targets={targets:?} value={value:?}");
            assert_eq!(wb.links.len(), 2);
            assert!(f.contains("[1]") && f.contains("[2]"), "{f}");
            for (i, link) in wb.links.iter().enumerate() {
                assert!(link.target.contains(&format!("src{i}/预算.xlsx")), "{targets:?}");
                assert!(!link.target.contains("(2)"));
                assert_eq!(link.cache.get(&(0, 0, 0)), Some(&Value::Number(11. * (i + 1) as f64)));
                assert!(link.cache.get(&(0, 1, 0)).is_none());
            }
            assert_eq!(value, Value::Number(33.));
        };
        verify(&app.wb);
        let path = app.wb.path.clone().unwrap();
        sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
        let mut read = sheetcore::xlsx::load(&path).unwrap();
        verify(&read);
        sheetcore::formula::recalc_all_force(&mut read);
        verify(&read);
        assert!(app.apply_undo(false));
        drain_silent_recalc(&mut app);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(11.));
    }
}

#[test]
fn closing_unsaved_source_keeps_external_formula_draft_until_cancel_or_repick() {
    let env = crate::test_env::TestEnv::new("pick-closed-unsaved");
    env.sc("SC_AUTO_SHARE", "0");
    for fill in [false, true] {
        let mut app = draft_with_source_tabs(&env, false, true);
        let pending = app.editing.as_ref().unwrap().buf.clone();
        assert!(app.wb.dirty && app.wb.path.is_none());
        app.force_close_tab(2); // Discard the unsaved source at the close prompt.
        assert_eq!(app.workspace.active_tab, 0);
        assert_eq!(app.workspace.tabs.len(), 2);
        assert_eq!(app.editing.as_ref().unwrap().buf, pending);
        let before = (app.wb.links.clone(), app.undo.depth(), app.doc_gen, app.wb.dirty);
        let ok = if fill {
            app.sel_end = (0, 1);
            app.commit_edit_fill_selection()
        } else {
            app.commit_edit(None)
        };
        eprintln!("closed unsaved fill={fill} committed={ok} links={} status={}", app.wb.links.len(), app.status);
        assert!(!ok);
        assert!(app.status.contains("重新") || app.status.contains("again"));
        assert_eq!(app.editing.as_ref().unwrap().buf, pending);
        crate::audit_history_tests::save(&mut app);
        assert!(!env.path("summary.xlsx").exists());
        assert_eq!(app.editing.as_ref().unwrap().buf, pending);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(11.));
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Empty);
        assert_eq!((app.wb.links.clone(), app.undo.depth(), app.doc_gen, app.wb.dirty), before);
        app.cancel_edit();
        assert!(app.editor.edit_picked_books.is_empty());
        assert_eq!((app.wb.links.clone(), app.undo.depth(), app.doc_gen, app.wb.dirty), before);
    }
}

#[test]
fn closed_pick_rechecks_range_before_fill_and_accepts_only_covered_operands() {
    let env = crate::test_env::TestEnv::new("pick-range-recheck");
    env.sc("SC_AUTO_SHARE", "0");
    let mut app = draft_with_source_tabs(&env, true, true);
    app.request_close_tab(2);
    let original = app.editing.as_ref().unwrap().buf.clone();
    let (prefix, address) = original.rsplit_once('!').unwrap();
    assert_eq!(address, "$A$1");
    let before = (app.wb.links.clone(), app.undo.depth(), app.doc_gen, app.wb.dirty);
    for changed in ["$A$2", "A1"] {
        let draft = format!("{prefix}!{changed}");
        app.editing.as_mut().unwrap().buf = draft.clone();
        app.sel_end = (0, 1);
        assert!(!app.commit_edit_fill_selection(), "{draft}");
        assert_eq!(app.editing.as_ref().unwrap().buf, draft);
        assert_eq!((app.wb.links.clone(), app.undo.depth(), app.doc_gen, app.wb.dirty), before);
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Empty);
    }
    app.editing.as_mut().unwrap().buf = format!("{original}+1");
    app.sel_end = (0, 1);
    assert!(app.commit_edit_fill_selection(), "{}", app.status);
    drain_silent_recalc(&mut app);
    assert_eq!(app.undo.depth().0, before.1.0 + 1);
    for c in [0, 1] {
        assert_eq!(app.wb.sheet(0).value(0, c), Value::Number(34.));
    }
    assert_eq!(app.wb.links.len(), 2);
    assert_eq!(app.wb.links[1].target, "src1/预算.xlsx");
    assert!(app.apply_undo(false));
    drain_silent_recalc(&mut app);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(11.));
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Empty);
}

#[test]
fn discarded_or_large_closed_pick_never_falls_back_to_alias_after_a_retry() {
    let env = crate::test_env::TestEnv::new("pick-closed-retry");
    env.sc("SC_AUTO_SHARE", "0");
    for discard in [false, true] {
        let mut app = draft_with_source_tabs(&env, true, true);
        if discard {
            app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(66.), formula: None });
            app.wb.dirty = true;
            // The close dialog's Discard command closes without a save.
            app.force_close_tab(2);
        } else {
            let ed = app.editing.as_mut().unwrap();
            ed.buf.push_str(":$A$4097");
            app.request_close_tab(2);
        }
        assert_eq!(app.workspace.active_tab, 0);
        assert_eq!(app.workspace.tabs.len(), 2);
        let before = (app.wb.links.clone(), app.undo.depth(), app.doc_gen);
        let draft = app.editing.as_ref().unwrap().buf.clone();
        assert!(!app.commit_edit(None), "{draft}");
        assert_eq!(app.editing.as_ref().unwrap().buf, draft);
        assert_eq!((app.wb.links.clone(), app.undo.depth(), app.doc_gen), before);
        // Removing the unavailable operand is allowed without a hidden alias.
        app.editing.as_mut().unwrap().buf = "=2+3".into();
        assert!(app.commit_edit(None));
        drain_silent_recalc(&mut app);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(5.));
        assert_eq!(app.wb.links.len(), 1);
    }
}

#[test]
fn closing_parked_and_active_picks_before_save_persists_two_exact_paths() {
    use crate::audit_history_tests::{open, save};
    let env = crate::test_env::TestEnv::new("pick-closed-both");
    env.sc("SC_AUTO_SHARE", "0");
    let mut app = draft_with_source_tabs(&env, true, false);
    let pending = app.editing.as_ref().unwrap().buf.clone();
    assert!(pending.contains("预算.xlsx (2)"));
    app.request_close_tab(1); // parked first source, still viewing the second source
    assert_eq!(app.workspace.tabs.len(), 2);
    app.request_close_tab(1);
    assert_eq!(app.workspace.tabs.len(), 1);
    assert_eq!(app.editing.as_ref().unwrap().buf, pending);
    assert!(app.wb.links.is_empty());
    let path = env.path("summary.xlsx");
    save(&mut app); // finish_pending_edit, dispatch the real save, then collect its receipt
    assert!(app.editing.is_none() && !app.wb.dirty, "{}", app.status);
    let check = |wb: &sheetcore::Workbook| {
        assert_eq!(wb.links.len(), 2);
        assert_eq!(wb.links[0].target, "src0/预算.xlsx");
        assert_eq!(wb.links[1].target, "src1/预算.xlsx");
        for (i, link) in wb.links.iter().enumerate() {
            assert_eq!(link.cache.get(&(0, 0, 0)), Some(&Value::Number(11. * (i + 1) as f64)));
            assert!(link.cache.get(&(0, 1, 0)).is_none());
        }
        assert_eq!(wb.sheet(0).value(0, 0), Value::Number(33.));
    };
    check(&app.wb);
    drop(app);
    let mut read = open(&path, "Editor");
    check(&read.wb);
    sheetcore::formula::recalc_all_force(&mut read.wb);
    check(&read.wb);
}

#[test]
fn first_path_receipt_changes_only_the_same_unsaved_source_and_only_once() {
    let env = crate::test_env::TestEnv::new("m3-first-path-guard");
    env.sc("SC_AUTO_SHARE", "0");
    let mut a = crate::SheetApp::new_with_context(&egui::Context::default(), None);
    a.workspace.show_start = false;
    a.workspace.has_open_workbook = true;
    a.app.autosave = false;
    a.doc.collab.auto_share = false;
    let first = a.doc_uid;
    a.open_in_new_tab(PathBuf::new());
    let second = a.doc_uid;
    a.open_in_new_tab(PathBuf::new());
    let report = a.doc_uid;
    assert!(first != second && second != report && first != report);
    let chosen = env.path("chosen.xlsx");
    let path = env.path("Ledger.xlsx");
    a.wb.path = Some(env.path("Summary.xlsx"));
    a.wb.calc_manual = true;
    let (target, abs) = xlink_file_targets(a.wb.path.as_deref(), &chosen).unwrap();
    // Synthesize a previously edited slot and an explicitly repointed slot.
    for (index, source, name) in [
        (1, first, "未命名"), (2, second, "未命名"),
        (3, first, "repointed.xlsx"), (4, first, "Untitled"),
    ] {
        let mut link = ExternalBook {
            index, target: name.into(), sheets: vec!["Sheet1".into()], ..Default::default()
        };
        link.cache.insert((0, 0, 0), Value::Number(index as f64));
        if index == 4 {
            link.target.clone_from(&target);
            link.abs = Some(abs.clone());
        }
        a.wb.links.push(link);
        a.app.xlink_tab_uids.insert((report, index), source);
        a.app.xlink_tab_gens.insert((report, index), OpenTabSync {
            source_uid: source, target: "未命名".into(), abs: None, state: None,
        });
    }
    a.wb.dirty = false;
    let generation = a.doc_gen;
    let history = a.undo.depth();
    let original = a.wb.links.clone();
    a.doc.collab.room_lost = true;
    a.bind_first_saved_source(first, &path);
    assert_eq!(a.wb.links, original);
    assert!(!a.wb.dirty);
    assert_eq!(a.doc_gen, generation);
    a.doc.collab.room_lost = false;
    a.bind_first_saved_source(first, &path);
    let expected = xlink_file_targets(a.wb.path.as_deref(), &path).unwrap();
    let accepted = a.wb.links.clone();
    let mut wanted = original;
    wanted[0].target = expected.0;
    wanted[0].abs = Some(expected.1);
    assert_eq!(accepted, wanted);
    assert!(a.wb.dirty && a.wb.calc_manual);
    assert_eq!(a.doc_gen, generation + 1);
    a.bind_first_saved_source(first, &env.path("different-copy.xlsx"));
    assert_eq!(a.wb.links, accepted);
    assert_eq!(a.doc_gen, generation + 1);
    assert_eq!(a.undo.depth(), history);
}
