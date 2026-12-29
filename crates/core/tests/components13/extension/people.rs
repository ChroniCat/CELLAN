use super::*;
use sheetcore::{
    model::CellRef,
    notes::{ThreadEntry, ThreadedComment, new_ooxml_guid},
};

const TC: &str = "http://schemas.microsoft.com/office/spreadsheetml/2018/threadedcomments";

fn link(p: &Path, owner: &str, kind: &str) -> String {
    let raw = xml(p, &rels(owner));
    let doc = Document::parse(&raw).unwrap();
    let ty = format!("http://schemas.microsoft.com/office/2017/10/relationships/{kind}");
    let item = one(
        doc.root_element().children().filter(|n| {
            n.has_tag_name((PKG, "Relationship")) && attr(*n, "Type") == Some(ty.as_str())
        }),
        kind,
    );
    assert_eq!(attr(item, "TargetMode").unwrap_or("Internal"), "Internal");
    let target = attr(item, "Target").unwrap();
    let mut dirs: Vec<_> = if target.starts_with('/') {
        vec![]
    } else {
        owner.rsplit_once('/').unwrap().0.split('/').collect()
    };
    for word in target.split('/') {
        match word {
            "" | "." => (),
            ".." => {
                dirs.pop().unwrap();
            }
            _ => dirs.push(word),
        }
    }
    let part = dirs.join("/");
    assert_eq!(parts(p).iter().filter(|s| **s == part).count(), 1);
    part
}

fn entry(author: &str) -> ThreadEntry {
    ThreadEntry {
        id: new_ooxml_guid(),
        author: author.to_owned(),
        timestamp: "2026-12-01T12:00:00Z".into(),
        text: format!("Comment by {author}"),
    }
}

fn people(p: &Path) -> std::collections::BTreeMap<String, [String; 3]> {
    let path = link(p, WB, "person");
    check_type(p, &path, "application/vnd.ms-excel.person+xml");
    let raw = xml(p, &path);
    let doc = Document::parse(&raw).unwrap();
    let mut list = std::collections::BTreeMap::new();
    for el in doc
        .root_element()
        .children()
        .filter(|n| n.has_tag_name((TC, "person")))
    {
        let info = ["displayName", "userId", "providerId"].map(|k| attr(el, k).unwrap().to_owned());
        assert!(
            list.insert(attr(el, "id").unwrap().to_owned(), info)
                .is_none()
        );
    }
    list
}

fn messages(p: &Path, sheet: &str) -> Vec<(String, String, String)> {
    let path = link(p, &named_sheet(p, sheet), "threadedComment");
    let raw = xml(p, &path);
    let doc = Document::parse(&raw).unwrap();
    doc.root_element()
        .children()
        .filter(|n| n.has_tag_name((TC, "threadedComment")))
        .map(|n| {
            (
                attr(n, "id").unwrap().to_owned(),
                attr(n, "personId").unwrap().to_owned(),
                child(n, TC, "text").text().unwrap().to_owned(),
            )
        })
        .collect()
}

#[test]
fn people_457_458_keep_identity_for_an_unrelated_note_and_resolve_the_actual_reply_target() {
    compare_persons(false);
}

#[test]
fn people_458_append_a_reply_without_using_an_orphan_or_an_implicit_target() {
    compare_persons(true);
}

fn compare_persons(reply: bool) {
    let dir = tempfile::tempdir().unwrap();
    for (same, custom) in [(false, true), (true, true), (true, false), (false, false)] {
        let p = dir
            .path()
            .join(format!("people-{same}-{custom}-{reply}.xlsx"));
        let mut seed = Workbook::new_blank();
        seed.sheet_mut(0).name = "One".into();
        seed.sheets.push(Sheet::new("Two"));
        let key = CellRef::new(0, 0);
        for (i, entries) in [
            vec![entry("WriterA"), entry("WriterB")],
            vec![entry("WriterC")],
        ]
        .into_iter()
        .enumerate()
        {
            let sh = seed.sheet_mut(i);
            sh.threads.insert(
                key,
                ThreadedComment {
                    r: 0,
                    c: 0,
                    resolved: false,
                    entries,
                },
            );
            sh.threads_dirty = true;
        }
        xlsx::save_atomic(&p, &seed).unwrap();
        let normal = "xl/persons/person.xml";
        let current = if custom {
            "xl/persons/person2.xml"
        } else {
            normal
        };
        if custom {
            replace(&p, &rels(WB), "persons/person.xml", "persons/person2.xml");
            replace(&p, CT, normal, current);
            move_entry(&p, normal, current);
        }
        let mut raw = xml(&p, current)
            .replace("userId=\"Writer", "userId=\"Account-Writer")
            .replace("providerId=\"None\"", "providerId=\"Test\"");
        if same {
            raw = raw.replace("displayName=\"WriterB\"", "displayName=\"WriterA\"");
        }
        assert_eq!(raw.matches("Account-Writer").count(), 3);
        assert_eq!(raw.matches("providerId=\"Test\"").count(), 3);
        append_entry(&p, current, raw.as_bytes()).unwrap();
        let decoy = raw.replace("Account-Writer", "Orphan-Writer");
        if same && custom {
            append_entry(&p, normal, decoy.as_bytes()).unwrap();
            declare(&p, normal, "application/vnd.ms-excel.person+xml");
        }
        let before = people(&p);
        let originals = messages(&p, "One");
        let other = messages(&p, "Two");
        assert_eq!((before.len(), originals.len(), other.len()), (3, 2, 1));
        assert_ne!(originals[0].1, originals[1].1);
        assert_eq!(
            before[&originals[0].1][0] == before[&originals[1].1][0],
            same
        );
        let mut b = checked_load(&p);
        if reply {
            let mut t = b.sheet(0).threads[&key].clone();
            t.entries.push(entry("WriterD"));
            b.sheet_mut(0).threads.insert(key, t);
            b.sheet_mut(0).threads_dirty = true;
        } else {
            put_note(b.sheet_mut(0), "Ordinary note");
            assert!(!b.sheet(0).threads_dirty);
        }
        b.dirty = true;
        for pass in 1..=2 {
            if pass == 2 {
                b.sheet_mut(1).set(4, 6, number(30.));
                b.dirty = true;
            }
            save(&p, &mut b);
            assert_eq!(link(&p, WB, "person"), current);
            if custom && same {
                assert_eq!(xml(&p, normal), decoy);
            } else if custom {
                assert!(read_part_file(&p, normal).is_none());
            }
            let now = people(&p);
            assert_eq!(now.len(), before.len() + usize::from(reply));
            for (id, row) in &before {
                assert_eq!(now.get(id), Some(row));
            }
            let local = messages(&p, "One");
            assert_eq!(local.len(), 2 + usize::from(reply));
            assert_eq!(&local[..2], originals.as_slice());
            assert_eq!(messages(&p, "Two"), other);
            if reply {
                assert_eq!(now[&local[2].1][0], "WriterD");
                assert_eq!(local[2].2, "Comment by WriterD");
            } else {
                assert_eq!(xml(&p, current), raw);
            }
            let fresh = checked_load(&p);
            assert_eq!(fresh.sheet(0).threads[&key].entries.len(), local.len());
            if !reply {
                assert_eq!(
                    fresh.sheet(0).notes[&CellRef::new(3, 2)].text,
                    "Ordinary note"
                );
            }
        }
    }
}

#[test]
fn adjacent_446_note_change_preserves_the_original_run_and_its_vml_anchor() {
    use sheetcore::notes::Note;
    let dir = tempfile::tempdir().unwrap();
    let update = |w: &mut Workbook, k: u32, text: &str| {
        let sh = w.sheet_mut(0);
        sh.notes.insert(
            CellRef::new(k, k),
            Note {
                r: k,
                c: k,
                text: text.into(),
                author: "Sheet".into(),
            },
        );
        sh.notes_dirty = true;
        w.dirty = true;
    };
    for k in [2, 1] {
        let p = dir.path().join(format!("note-{k}.xlsx"));
        let mut seed = Workbook::new_blank();
        seed.sheet_mut(0).name = "Data".into();
        update(&mut seed, 0, "note0");
        update(&mut seed, 2, "note2");
        xlsx::save_atomic(&p, &seed).unwrap();
        let sheet = named_sheet(&p, "Data");
        let c = related(&p, &sheet, "comments", None);
        let v = sheet_rel(&p, &sheet, "legacyDrawing", "vmlDrawing");
        let revised = xml(&p, &c).replacen("<rPr>", "<rPr><b/>", 1);
        let layout = xml(&p, &v)
            .replacen("width:108pt", "width:183pt", 1)
            .replacen("visibility:hidden", "visibility:visible", 1)
            .replacen(
                "<x:Anchor>1, 15, 0, 10, 3, 15, 4, 4",
                "<x:Visible/><x:Anchor>3, 15, 1, 10, 7, 15, 6, 4",
                1,
            );
        append_entry(&p, &c, revised.as_bytes()).unwrap();
        append_entry(&p, &v, layout.as_bytes()).unwrap();
        let original = || {
            let sh = named_sheet(&p, "Data");
            let notes = xml(&p, &related(&p, &sh, "comments", None));
            let d = Document::parse(&notes).unwrap();
            let node = one(
                d.descendants()
                    .filter(|n| n.has_tag_name((NS, "comment")) && attr(*n, "ref") == Some("A1")),
                "A1",
            );
            assert!(node.descendants().any(|n| n.has_tag_name((NS, "b"))));
            let vml = xml(&p, &sheet_rel(&p, &sh, "legacyDrawing", "vmlDrawing"));
            let vdoc = Document::parse(&vml).unwrap();
            let x = "urn:schemas-microsoft-com:office:excel";
            let client = one(
                vdoc.descendants().filter(|n| {
                    n.has_tag_name((x, "ClientData"))
                        && attr(*n, "ObjectType") == Some("Note")
                        && child(*n, x, "Row").text() == Some("0")
                        && child(*n, x, "Column").text() == Some("0")
                }),
                "A1 note shape",
            );
            let shape = client.parent().unwrap();
            let style = attr(shape, "style").unwrap();
            assert!(style.contains("width:183pt") && style.contains("visibility:visible"));
            child(client, x, "Visible");
            assert_eq!(
                child(client, x, "Anchor").text(),
                Some("3, 15, 1, 10, 7, 15, 6, 4")
            );
            (
                notes[node.range()].to_owned(),
                vml[shape.range()].to_owned(),
            )
        };
        let before = original();
        let mut w = checked_load(&p);
        update(&mut w, k, "changed");
        save(&p, &mut w);
        assert_eq!(original(), before);
        let saved = checked_load(&p);
        assert_eq!(saved.sheet(0).notes[&CellRef::new(0, 0)].text, "note0");
        assert_eq!(saved.sheet(0).notes[&CellRef::new(k, k)].text, "changed");
    }
}

// #445 / #446. Moving a note removes an old slot even if the count stays
// constant. A package-level index may refer to it from outside that note.
#[test]
fn relocating_446_one_note_checks_extensions_outside_the_removed_slot() {
    use sheetcore::notes::Note;
    let dir = tempfile::tempdir().unwrap();
    for case in ["plain", "extension", "sibling-attribute"] {
        let p = dir.path().join(format!("relocate-{case}.xlsx"));
        let mut seed = Workbook::new_blank();
        seed.sheet_mut(0).name = "Data".into();
        for (k, text) in [(0, "keep"), (2, "move")] {
            seed.sheet_mut(0).notes.insert(
                CellRef::new(k, k),
                Note { r: k, c: k, author: "Author".into(), text: text.into() },
            );
        }
        seed.sheet_mut(0).notes_dirty = true;
        xlsx::save_atomic(&p, &seed).unwrap();
        let sheet = named_sheet(&p, "Data");
        let part = related(&p, &sheet, "comments", None);
        let original = xml(&p, &part).replacen("<rPr>", "<rPr><b/>", 1);
        assert!(original.contains("<rPr><b/>"));
        let raw = match case {
            "plain" => original.clone(),
            "extension" => original.replacen(
                "</comments>",
                r#"<extLst><ext uri="urn:note-slot"><v:index xmlns:v="urn:notes" ref="C3"/></ext></extLst></comments>"#,
                1,
            ),
            _ => original.replacen(
                r#"<comment ref="A1""#,
                r#"<comment xmlns:v="urn:notes" v:peer="C3" ref="A1""#,
                1,
            ),
        };
        assert_eq!(raw == original, case == "plain");
        append_entry(&p, &part, raw.as_bytes()).unwrap();
        let before = std::fs::read(&p).unwrap();
        let mut w = checked_load(&p);
        let sh = w.sheet_mut(0);
        let mut moved = sh.notes.remove(&CellRef::new(2, 2)).unwrap();
        moved.r = 1;
        moved.c = 1;
        sh.notes.insert(CellRef::new(1, 1), moved);
        sh.notes_dirty = true;
        w.dirty = true;
        if case == "plain" {
            save(&p, &mut w);
            let saved = checked_load(&p);
            let sh = saved.sheet(0);
            assert_eq!(sh.notes.len(), 2);
            assert_eq!(sh.notes[&CellRef::new(0, 0)].text, "keep");
            assert_eq!(sh.notes[&CellRef::new(1, 1)].text, "move");
            assert!(xml(&p, &part).contains("<rPr><b/>"));
        } else {
            let result = xlsx::save_snapshot_with_receipt(&p, w.clone());
            let err = result.err().expect("a foreign note index must prevent relocation");
            assert!(format!("{err:#}").contains("批注含有扩展数据"), "{case}: {err:#}");
            assert_eq!(std::fs::read(&p).unwrap(), before);
            assert!(w.dirty && w.sheet(0).notes_dirty);
            assert_eq!(w.sheet(0).notes[&CellRef::new(1, 1)].text, "move");
            assert_eq!(checked_load(&p).sheet(0).notes[&CellRef::new(2, 2)].text, "move");
        }
    }
}
