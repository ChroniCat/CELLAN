//! Exercise the host's conditional patch contract, confirmed per-site history, structural
//! broadcasts and late joins using editable inputs compared with a separate local workbook.
use sheetcore::{
    Cell, Sheet, Value, Workbook,
    cell_shift_patch::ConditionalPastePatch,
    cells::Shift,
    model::CellRef,
    notes::Note,
    refs::Axis,
    richtext::RichRun,
    structural::{CellShift, Structural},
    style::CellStyle,
    sync::{CellShiftPhase, Msg, SheetMetaKind, SheetTabSync},
    tx::{DefinedNameIntent, RoomTxPatch, SheetTabIntent, TxIntent, TxOverlay, WorkbookTx},
    undo::UndoStack,
};
use std::{collections::BTreeMap, sync::Arc};
#[path = "support/stress.rs"]
mod stress;

fn txt(t: impl Into<String>) -> Cell {
    Cell {
        value: Value::Text(t.into().into()),
        formula: None,
    }
}

fn fixture(site: usize) -> Workbook {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Ledger".into();
    wb.sheets.push(Sheet::new("Totals"));
    // Local style IDs can differ even when the shared style definitions are identical.
    for i in 0..site {
        wb.styles.intern(CellStyle {
            indent: i as u8 + 1,
            ..CellStyle::default_dark()
        });
    }
    let sid = wb.styles.intern_with_quote(
        CellStyle {
            italic: true,
            ..CellStyle::default_dark()
        },
        true,
    );
    let sh = &mut wb.sheets[0];
    for r in 0..6 {
        sh.set(r, 0, txt(format!("项目{r}")));
    }
    sh.set_style(0, 0, sid);
    sh.set_row_style(8, sid);
    sh.set_col_style(9, sid);
    sh.rows.set(8, 22.0);
    sh.hidden_rows_user.insert(9);
    sh.notes.insert(
        CellRef::new(0, 0),
        Note {
            r: 0,
            c: 0,
            author: "林".into(),
            text: "复核".into(),
        },
    );
    sh.rich.insert(
        (0, 0),
        vec![RichRun {
            bold: true,
            ..RichRun::plain("项目0")
        }],
    );
    sh.merges.push((10, 4, 10, 5));
    wb.sheets[1].set(
        0,
        0,
        Cell {
            formula: Some("=Ledger!A1".into()),
            value: Value::Number(site as f64),
        },
    );
    wb.names
        .push(("LedgerTop".into(), None, "Ledger!$A$1".into()));
    wb
}

fn assert_state(actual: &Workbook, model: &Workbook, seed: usize, step: usize) {
    assert_eq!(
        actual.sheets.len(),
        model.sheets.len(),
        "seed {seed} step {step}"
    );
    assert_eq!(actual.names, model.names, "names seed {seed} step {step}");
    for (a, b) in actual.sheets.iter().zip(&model.sheets) {
        assert_eq!(a.name, b.name, "name seed {seed} step {step}");
        assert_eq!(a.merges, b.merges, "merges seed {seed} step {step}");
        assert_eq!(a.notes, b.notes, "notes seed {seed} step {step}");
        assert_eq!(a.rich, b.rich, "rich seed {seed} step {step}");
        assert_eq!(a.rows.custom_pairs(), b.rows.custom_pairs());
        assert_eq!(a.hidden_rows_user, b.hidden_rows_user);
        let axes = |sh: &Sheet, wb: &Workbook| {
            [&sh.row_styles, &sh.col_styles].map(|styles| {
                styles
                    .iter()
                    .map(|(&idx, &sid)| {
                        (idx, (wb.styles.get(sid).clone(), wb.styles.quote_of(sid)))
                    })
                    .collect::<BTreeMap<_, _>>()
            })
        };
        assert_eq!(
            axes(a, actual),
            axes(b, model),
            "axis styles seed {seed} step {step}"
        );
        let capture = |sheet: &Sheet, wb: &Workbook| -> BTreeMap<_, _> {
            sheet
                .iter_with_styles()
                .map(|(k, cell, sid)| {
                    let input = cell.map(|v| {
                        if let Some(f) = v.formula() {
                            Cell {
                                formula: Some(f.into()),
                                value: Value::Empty,
                            }
                        } else {
                            v.to_cell()
                        }
                    });
                    let style = sid.map(|id| (wb.styles.get(id).clone(), wb.styles.quote_of(id)));
                    (k, (input, style))
                })
                .collect()
        };
        assert_eq!(
            capture(a, actual),
            capture(b, model),
            "cells seed {seed} step {step} {}",
            a.name
        );
    }
}

fn wire(message: Msg) -> Msg {
    let message: Msg = serde_json::from_slice(&serde_json::to_vec(&message).unwrap()).unwrap();
    assert!(message.is_within_limits());
    message
}

struct Site {
    book: Workbook,
    history: UndoStack,
}

impl Site {
    fn new(book: Workbook, index: usize) -> Self {
        let mut history = UndoStack::new();
        history.set_site(index as u32 + 1);
        Self { book, history }
    }
}

struct Room {
    sites: Vec<Site>,
    sequence: u64,
    revision: usize,
}

impl Room {
    // Follow the core acceptance/replay APIs also used by the app's host and replicas.
    fn submit(&mut self, site: usize, id: u64, phase: CellShiftPhase, patch: RoomTxPatch) -> bool {
        let request = Msg::RoomTxRequest {
            site: site as u32 + 1,
            id,
            phase,
            revision: self.revision,
            patch: Arc::new(patch),
        };
        if !request.is_within_limits() {
            return false;
        }
        let request = wire(request);
        let Msg::RoomTxRequest {
            site: owner, patch, ..
        } = request
        else {
            unreachable!()
        };
        let forward = phase != CellShiftPhase::Undo;
        let host = &mut self.sites[0].book;
        let accepted = if phase == CellShiftPhase::Forward {
            let Some(canonical) = patch.canonical_forward(host) else {
                return false;
            };
            Arc::new(canonical)
        } else {
            if !patch.matches(host, forward) {
                return false;
            }
            patch
        };
        assert!(accepted.apply(host, forward));
        self.sequence += 1;
        let commit = wire(Msg::RoomTxCommitted {
            site: owner,
            id,
            phase,
            first_ts: self.sequence * 1000,
            seq: self.sequence,
            patch: accepted,
        });
        let Msg::RoomTxCommitted { patch, .. } = commit else {
            unreachable!()
        };
        for replica in &mut self.sites[1..] {
            assert!(patch.matches_replica(&replica.book, forward));
            assert!(patch.apply_committed(&mut replica.book, forward));
        }
        let author = &mut self.sites[site];
        if phase == CellShiftPhase::Forward {
            author
                .history
                .push_room_tx_patch(id, Arc::new(patch.to_tx_patch()), &author.book);
        } else {
            let redo = phase == CellShiftPhase::Redo;
            assert!(!author.history.confirm_room_tx_patch(id + 1_000_000, redo));
            assert!(author.history.confirm_room_tx_patch(id, redo));
            assert!(!author.history.confirm_room_tx_patch(id, redo));
        }
        true
    }

    fn replay(&mut self, site: usize, redo: bool) -> bool {
        let editor = &self.sites[site];
        let (id, entry) = editor.history.next_room_tx_patch(redo).unwrap();
        assert!(
            editor
                .history
                .room_shift_history_matches(&editor.book, redo, false)
        );
        let phase = if redo {
            CellShiftPhase::Redo
        } else {
            CellShiftPhase::Undo
        };
        self.submit(site, id, phase, (*entry).clone().into())
    }

    fn broadcast(&mut self, msg: Msg) {
        let msg = wire(msg);
        for node in &mut self.sites {
            match &msg {
                Msg::Structural { sheet, op, .. } => {
                    sheetcore::structural::apply_structural_wb(&mut node.book, *sheet, op)
                }
                Msg::SheetMetaOp {
                    kind: SheetMetaKind::SheetTab(SheetTabSync::Rename { index, name }),
                    ..
                } => {
                    assert!(sheetcore::sheet_ops::rename_sheet(
                        &mut node.book,
                        *index,
                        name
                    ));
                }
                _ => unreachable!(),
            }
        }
        self.revision += 1;
    }

    fn late_join(&self) -> Workbook {
        let host = &self.sites[0].book;
        let overlay = TxOverlay::capture(host);
        let snapshot: TxOverlay =
            serde_json::from_slice(&serde_json::to_vec(&overlay).unwrap()).unwrap();
        let mut join = Workbook::new_blank();
        for (si, src) in host.sheets.iter().enumerate() {
            if si >= join.sheets.len() {
                join.sheets.push(Sheet::new(format!("Sheet{}", si + 1)));
            }
            for (k, cell) in src.iter() {
                join.sheets[si].set(k.row, k.col, cell.into_owned());
            }
        }
        // The room installs the input snapshot first, then adopts the host's sheet names,
        // palette, notes and structural metadata from its snapshot at the same sequence.
        assert!(snapshot.apply_to_adopting_sheets(&mut join));
        join
    }
}

fn rich_write(wb: &mut Workbook, si: usize, row: u32, col: u32, text: &str) {
    let sid = wb.styles.intern_with_quote(
        CellStyle {
            bold: true,
            ..CellStyle::default_dark()
        },
        true,
    );
    let sh = &mut wb.sheets[si];
    sh.set(row, col, txt(text));
    sh.set_style(row, col, sid);
    sh.rich.insert(
        (row, col),
        vec![RichRun {
            italic: true,
            ..RichRun::plain(text)
        }],
    );
}

fn cut(wb: &mut Workbook, row: u32) {
    let src = &mut wb.sheets[0];
    let text = src.remove(row, 1).unwrap().value;
    src.set_style(row, 1, 0);
    let Value::Text(text) = text else {
        unreachable!()
    };
    rich_write(wb, 1, row, 2, &text);
}

#[test]
fn confirmed_room_transactions_match_local_edits_and_late_join() {
    let steps = stress::count("CELLAN_STRESS_STEPS", 14);
    for seed in 0..stress::count("CELLAN_STRESS_SEEDS", 4) {
        let mut rng = stress::Rng::new(seed);
        let members = 3 + rng.below(3);
        let mut room = Room {
            sites: (0..members).map(|i| Site::new(fixture(i), i)).collect(),
            sequence: 0,
            revision: 0,
        };
        let mut model = fixture(0);
        for step in 0..steps {
            let actor = 1 + rng.below(members - 1);
            let rival = (actor + 1) % members;
            let id = 1 + (step as u64) * 10;
            let row = 15 + rng.below(28) as u32;
            match step % 7 {
                0 | 1 => {
                    let target = format!("凭证{seed}-{step}");
                    let mut projected = room.sites[actor].book.clone();
                    rich_write(&mut projected, 0, row, 1, &target);
                    let patch = ConditionalPastePatch::between(
                        &room.sites[actor].book,
                        &projected,
                        0,
                        false,
                        true,
                    )
                    .unwrap();
                    assert!(room.submit(
                        actor,
                        id,
                        CellShiftPhase::Forward,
                        RoomTxPatch::ConditionalPaste(patch)
                    ));
                    rich_write(&mut model, 0, row, 1, &target);

                    // Concurrent edit changes one guarded cell. The stale two-sheet cut must
                    // leave its other cells and the actor's confirmed undo cursor untouched.
                    let prepare_cut = |before: &Workbook| {
                        let mut after = before.clone();
                        cut(&mut after, row);
                        RoomTxPatch::ConditionalPaste(
                            ConditionalPastePatch::between_with_cut_targets(
                                before,
                                &after,
                                1,
                                true,
                                false,
                                [(row, 2)],
                            )
                            .unwrap(),
                        )
                    };
                    let stale = prepare_cut(&room.sites[actor].book);
                    let before = &room.sites[rival].book;
                    let mut after = before.clone();
                    let concurrent = format!("并发{seed}-{step}");
                    rich_write(&mut after, 1, row, 2, &concurrent);
                    let edit =
                        ConditionalPastePatch::between(before, &after, 1, false, true).unwrap();
                    assert!(room.submit(
                        rival,
                        id + 1,
                        CellShiftPhase::Forward,
                        RoomTxPatch::ConditionalPaste(edit)
                    ));
                    rich_write(&mut model, 1, row, 2, &concurrent);
                    let depth = room.sites[actor].history.depth();
                    let mut attempted = room.sites[0].book.clone();
                    assert!(!stale.apply(&mut attempted, true));
                    assert_state(&attempted, &model, seed, step);
                    assert!(!room.submit(actor, id + 2, CellShiftPhase::Forward, stale));
                    assert_eq!(room.sites[actor].history.depth(), depth);
                    for n in &room.sites {
                        assert_state(&n.book, &model, seed, step);
                    }
                    let fresh = prepare_cut(&room.sites[actor].book);
                    let previous = model.clone();
                    assert!(room.submit(actor, id + 3, CellShiftPhase::Forward, fresh));
                    cut(&mut model, row);
                    let expected_depth = room.sites[actor].history.depth();
                    assert!(room.replay(actor, false));
                    for n in &room.sites {
                        assert_state(&n.book, &previous, seed, step);
                    }
                    assert!(room.replay(actor, true));
                    assert_eq!(expected_depth, room.sites[actor].history.depth());
                    // Undo of the rival's write now conflicts with the cut's destination.
                    let rival_depth = room.sites[rival].history.depth();
                    if room.sites[rival]
                        .history
                        .next_room_tx_patch(false)
                        .is_some_and(|(tx, _)| tx == id + 1)
                    {
                        assert!(!room.replay(rival, false));
                        assert_eq!(rival_depth, room.sites[rival].history.depth());
                    }
                }
                2 => {
                    let sheet = &model.sheets[0];
                    let key = sheet.iter().next().unwrap().0;
                    let op = CellShift::new(
                        (key.row, key.col, key.row, key.col),
                        Shift::Horizontal,
                        true,
                    );
                    let intent = TxIntent::from_cell_shift(0, &op);
                    let patch = RoomTxPatch::prepare(&room.sites[actor].book, &intent).unwrap();
                    // This guest still has the earlier input on the same band. Its own
                    // legitimate proposal lacks an authoritative change that the host expects.
                    let mut lagging = room.sites[actor].book.clone();
                    lagging.sheets[0].set(key.row, key.col, txt("较早的草稿"));
                    let incomplete = RoomTxPatch::prepare(&lagging, &intent).unwrap();
                    assert!(!room.submit(actor, id, CellShiftPhase::Forward, incomplete));
                    for n in &room.sites {
                        assert_state(&n.book, &model, seed, step);
                    }
                    assert!(room.submit(actor, id, CellShiftPhase::Forward, patch));
                    WorkbookTx::execute(&mut model, intent, (0, key.row, key.col)).unwrap();
                }
                3 => {
                    let intent = TxIntent::from_axis_permute(0, Axis::Row, 1, 1, 3).unwrap();
                    let patch = RoomTxPatch::prepare(&room.sites[actor].book, &intent).unwrap();
                    assert!(room.submit(actor, id, CellShiftPhase::Forward, patch));
                    WorkbookTx::execute(&mut model, intent, (0, 0, 0)).unwrap();
                }
                4 => {
                    let stale = RoomTxPatch::prepare(
                        &room.sites[actor].book,
                        &TxIntent::from_axis_permute(0, Axis::Row, 1, 1, 2).unwrap(),
                    )
                    .unwrap();
                    let name = format!("Ledger{step}");
                    room.broadcast(Msg::SheetMetaOp {
                        site: actor as u32 + 1,
                        sheet: 0,
                        ts: id,
                        kind: SheetMetaKind::SheetTab(SheetTabSync::Rename {
                            index: 0,
                            name: name.clone(),
                        }),
                    });
                    WorkbookTx::execute(
                        &mut model,
                        TxIntent::from_sheet_tab(SheetTabIntent::Rename { index: 0, name }),
                        (0, 0, 0),
                    )
                    .unwrap();
                    assert!(!room.submit(actor, id, CellShiftPhase::Forward, stale));
                }
                5 => {
                    let op = if rng.below(2) == 0 {
                        Structural::InsertRows { at: 2, n: 1 }
                    } else {
                        Structural::DeleteRows { at: 2, n: 1 }
                    };
                    room.broadcast(Msg::Structural {
                        site: actor as u32 + 1,
                        sheet: 0,
                        op: op.clone(),
                    });
                    WorkbookTx::execute(&mut model, TxIntent::from_structural(0, &op), (0, 0, 0))
                        .unwrap();
                }
                _ => {
                    let intent = TxIntent::DefinedNames(DefinedNameIntent::Define {
                        name: format!("Section_{step}"),
                        scope: Some(1),
                        formula: format!("{}!$A$1", model.sheets[0].name),
                    });
                    let patch = RoomTxPatch::prepare(&room.sites[actor].book, &intent).unwrap();
                    assert!(room.submit(actor, id, CellShiftPhase::Forward, patch));
                    WorkbookTx::execute(&mut model, intent, (0, 0, 0)).unwrap();
                }
            }
            for n in &room.sites {
                assert_state(&n.book, &model, seed, step);
            }
            if step % 3 == 2 || step + 1 == steps {
                let joined = room.late_join();
                assert_state(&joined, &model, seed, step);
                // Reconnect a guest and let it submit new edits after adopting the snapshot.
                room.sites[actor] = Site::new(joined, actor);
            }
        }
    }
}
