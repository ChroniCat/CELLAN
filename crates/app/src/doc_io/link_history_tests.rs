//! Links between open workbooks across undo, repointing, closing and pasting.
use super::xlinks::tests::{linked_tabs, room_pair};
use super::xlinks::{poll_auto_xlinks, sync_xlinks_from_open_tabs, xlink_file_targets};
use eframe::egui;
use sheetcore::model::{Cell, Value};
use sheetcore::xlinks::ExternalBook;
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn finish_recalc(app: &mut crate::SheetApp) {
    let ctx = egui::Context::default();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        crate::recalc_sched::start_silent_recalc(app, &ctx);
        crate::recalc_sched::poll_silent_recalc(app);
        if app.doc.calc.bg_recalc_rx.is_none() && !app.tasks.needs_full {
            return;
        }
        assert!(Instant::now() < deadline, "{}", app.status);
        std::thread::sleep(Duration::from_millis(5));
    }
}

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
        let (mut a,_,_)=linked_tabs(&env,&format!("source-{n}.xlsx"));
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
        finish_recalc(&mut a);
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
    let (mut a,_,_)=linked_tabs(&env,"one.xlsx");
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
        finish_recalc(&mut a);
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
        let (mut a,path,_)=linked_tabs(&env,&format!("source-{edit}.xlsx"));
        a.app.autosave=false;
        a.sel=(0,0); a.sel_end=a.sel;
        a.begin_edit(Some("771".into())); assert!(a.commit_edit(None));
        a.switch_tab(0);
        a.wb.sheets.push(sheetcore::Sheet::new("Other"));
        sheetcore::xlsx::save_atomic(&path,&a.wb).unwrap();
        a.execute_local_tx(TxIntent::SheetTab(SheetTabIntent::Delete{index:0}),
            Some("删除表".into()),(0,0,0)).unwrap();
        a.switch_tab(1);
        finish_recalc(&mut a);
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
        finish_recalc(a);
        assert_eq!(a.wb.sheet(0).value(0,0),Value::Number(value*2.));
    };
    wait(&mut a,10.);
    a.open_in_new_tab(PathBuf::new());
    a.wb=sheetcore::xlsx::load(&path).unwrap();
    a.sel=(0,0); a.sel_end=a.sel;
    a.begin_edit(Some("55".into())); assert!(a.commit_edit(None));
    a.switch_tab(0);
    sync_xlinks_from_open_tabs(&mut *a,None);
    finish_recalc(&mut a);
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
        let (h,g) = room_pair(initial,"shared.xlsx");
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
        let (mut h,mut g)=room_pair(initial,"shared.xlsx");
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
