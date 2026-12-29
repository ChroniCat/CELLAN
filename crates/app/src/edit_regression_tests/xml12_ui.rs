//! Off-screen application fixtures and generated XML. This module has no production entry.
#![cfg(test)]

use super::*;
use crate::test_env::TestEnv;
use sheetcore::{
    Workbook as Book,
    fixups::{read_part_file, write_parts},
    xlsx,
};
use std::path::Path;
const WB: &str = "xl/workbook.xml";
const WR: &str = "xl/_rels/workbook.xml.rels";
const WS: &str = "xl/worksheets/sheet1.xml";
const NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const SST: &str = "xl/sharedStrings.xml";

fn sandbox(label: &'static str) -> TestEnv {
    let env = TestEnv::new(label);
    env.sc("SC_AUTO_SHARE", "0");
    assert!(!sheetcore::office_compat::enabled());
    env
}

fn settle(a: &mut SheetApp) {
    crate::audit_history_tests::wait(
        a,
        "recalc",
        |a| a.tasks.recalc_pending(),
        |a| {
            a.poll_silent_recalc();
            a.start_silent_recalc(&egui::Context::default());
        },
    );
}

fn open_sheet(p: &Path) -> Box<SheetApp> {
    let mut a = app();
    a.app.autosave = false;
    a.doc.collab.auto_share = false;
    a.workspace.has_open_workbook = true;
    a.workspace.show_start = false;
    a.app.prefs.autorecover = false;
    a.app.prefs.backup_enabled = false;
    a.app.prefs.local_history = false;
    a.open_path(p.to_owned());
    wait_open(&mut a);
    settle(&mut a);
    assert!(a.net.is_none() && !a.wb.load_incomplete, "{}", a.status);
    assert_eq!(
        a.wb.path.as_deref().unwrap().canonicalize().unwrap(),
        p.canonicalize().unwrap()
    );
    a
}

fn type_here(a: &mut SheetApp, r: u32, c: u32, val: &str) {
    crate::audit_history_tests::type_in(a, r, c, val);
    settle(a);
}

fn commit(a: &mut SheetApp) {
    settle(a);
    assert!(a.wb.dirty);
    crate::audit_history_tests::save(a);
    assert!(!a.wb.dirty && !a.has_pending_save(), "{}", a.status);
}

fn full(a: &mut SheetApp) {
    a.recalc_all_async();
    wait_open(a);
    settle(a);
}

fn part(p: &Path, k: &str) -> String {
    let bytes = read_part_file(p, k).unwrap();
    if bytes.starts_with(&[255, 254]) || bytes.starts_with(&[254, 255]) {
        assert_eq!(bytes.len() % 2, 0);
        let words = bytes[2..]
            .chunks_exact(2)
            .map(|x| {
                if bytes[0] == 255 {
                    u16::from_le_bytes([x[0], x[1]])
                } else {
                    u16::from_be_bytes([x[0], x[1]])
                }
            })
            .collect::<Vec<_>>();
        String::from_utf16(&words).unwrap()
    } else {
        String::from_utf8(bytes).unwrap()
    }
}

fn write(p: &Path, k: &str, raw: &str) {
    write_parts(p, &[(k.into(), raw.as_bytes().to_vec())]).unwrap();
}

// Independent of the writer and xml_scope. Resolve URIs on the complete part.
// Only plain attributes belong to OOXML scalar fields such as r, pid or date1904.
fn plain(e: &quick_xml::events::BytesStart<'_>, key: &str) -> Option<String> {
    e.attributes()
        .map(|a| a.unwrap())
        .find(|a| a.key.as_ref() == key)
        .map(|a| {
            quick_xml::escape::unescape(a.value.as_ref())
                .unwrap()
                .into_owned()
        })
}

fn visit(raw: &str, mut hit: impl FnMut(&[String], &quick_xml::events::BytesStart<'_>)) {
    use quick_xml::{
        events::Event,
        name::{Namespace, ResolveResult},
    };
    let mut reader = quick_xml::NsReader::from_str(raw);
    let mut path = Vec::<String>::new();
    loop {
        let (ns, ev) = reader.read_resolved_event().unwrap();
        match &ev {
            Event::Start(e) | Event::Empty(e) => {
                if ns == ResolveResult::Bound(Namespace(NS)) {
                    hit(&path, e);
                    path.push(e.local_name().as_ref().to_owned());
                } else {
                    path.push(String::from("!foreign"));
                }
                if matches!(ev, Event::Empty(_)) {
                    path.pop();
                }
            }
            Event::End(_) => {
                path.pop().unwrap();
            }
            Event::Eof => break,
            _ => {}
        }
    }
    assert!(path.is_empty());
}

fn children(raw: &str, root: &str) -> Vec<String> {
    let mut result = vec![];
    visit(raw, |path, e| {
        if path.len() == 1 && path[0] == root {
            result.push(e.local_name().as_ref().to_owned());
        }
    });
    result
}

fn direct_value(p: &Path, address: &str) -> (Option<String>, String) {
    use quick_xml::{
        events::Event,
        name::{Namespace, ResolveResult},
    };
    let raw = part(p, WS);
    let mut rd = quick_xml::NsReader::from_str(&raw);
    let mut expected = vec![];
    let mut path = Vec::<String>::new();
    let mut cell = None;
    loop {
        let (ns, ev) = rd.read_resolved_event().unwrap();
        match ev {
            Event::Start(e) => {
                let name = if ns == ResolveResult::Bound(Namespace(NS)) {
                    e.local_name().as_ref().to_owned()
                } else {
                    "!foreign".to_owned()
                };
                path.push(name);
                if path == ["worksheet", "sheetData", "row", "c"] {
                    cell = (plain(&e, "r").as_deref() == Some(address)).then(|| plain(&e, "t"));
                }
            }
            Event::Text(s) if path == ["worksheet", "sheetData", "row", "c", "v"] => {
                if let Some(ty) = &cell {
                    expected.push((ty.clone(), s.xml10_content().to_string()));
                }
            }
            Event::End(_) => {
                path.pop().unwrap();
            }
            Event::Eof => break,
            _ => {}
        }
    }
    assert_eq!(expected.len(), 1, "{address} in {raw}");
    expected.remove(0)
}

fn external(w: &mut Book, index: usize, file: &str, amount: f64) {
    let mut link = sheetcore::xlinks::ExternalBook {
        index,
        target: file.into(),
        sheets: vec!["Sheet1".into()],
        refreshed: true,
        ..Default::default()
    };
    link.cache.insert((0, 0, 0), Value::Number(amount));
    w.links.push(link);
}

// #261
#[test]
fn date1904_uses_decoded_native_attribute_for_display_and_saved_formula_cost() {
    use sheetcore::{model::DateSystem, style::CellStyle};
    let env = sandbox("xml12-date");
    for (i, (lexical, modern)) in [
        ("0", false),
        ("1", true),
        ("true", true),
        ("false", false),
        ("&#49;", true),
        ("&#x31;", true),
        ("t&#114;ue", true),
        ("&#x30;", false),
        ("f&#x61;lse", false),
        ("&#49;", true),
        ("&#48;", false),
        ("true", true),
        ("false", false),
    ]
    .into_iter()
    .enumerate()
    {
        let file = env.path(&format!("date{i}.xlsx"));
        let (date, serial, year, amount) = if modern {
            (DateSystem::D1904, "2024-01-01", 2024., 680.)
        } else {
            (DateSystem::D1900, "2019-12-31", 2019., 120.)
        };
        let mut w = Book::new_blank();
        w.date_system = date;
        let style = w.styles.intern(CellStyle {
            format: "yyyy-mm-dd".into(),
            ..Default::default()
        });
        let sh = w.sheet_mut(0);
        sh.set(0, 0, number(43830.));
        sh.set_style(0, 0, style);
        sh.set(
            0,
            1,
            Cell {
                formula: Some("=YEAR(A1)".into()),
                value: Value::Number(year),
            },
        );
        sh.set(
            0,
            2,
            Cell {
                formula: Some("=IF(YEAR(A1)=2024,680,120)".into()),
                value: Value::Number(amount),
            },
        );
        xlsx::save_atomic(&file, &w).unwrap();
        let mut book_xml = part(&file, WB);
        let at = book_xml.find("<workbookPr").unwrap();
        let end = at + book_xml[at..].find("/>").unwrap() + 2;
        let native = format!(r#"date1904="{lexical}""#);
        let foreign = format!(r#"xmlns:z="urn:other" z:date1904="{}""#, u8::from(!modern));
        let attrs = match i {
            9 | 10 => format!("{foreign} {native}"),
            11 | 12 => format!("{native} {foreign}"),
            _ => native,
        };
        book_xml.replace_range(at..end, &format!("<workbookPr {attrs}/>"));
        write(&file, WB, &book_xml);
        let check = |b: &Book| {
            assert_eq!(b.date_system, date, "{attrs}");
            assert_eq!(b.display_cell(0, 0, 0), serial, "{attrs}");
            assert_eq!(b.sheet(0).value(0, 1), Value::Number(year));
            assert_eq!(b.sheet(0).value(0, 2), Value::Number(amount));
        };
        check(&xlsx::load(&file).unwrap());
        let mut a = open_sheet(&file);
        check(&a.wb);
        full(&mut a);
        check(&a.wb);
        type_here(&mut a, 3, 2, "42");
        commit(&mut a);
        drop(a);
        assert_eq!(direct_value(&file, "B1").1.parse::<f64>().unwrap(), year);
        assert_eq!(direct_value(&file, "C1").1.parse::<f64>().unwrap(), amount);
        let saved = part(&file, WB);
        let mut seen = 0;
        visit(&saved, |path, e| {
            if path == ["workbook"] && e.local_name().as_ref() == "workbookPr" {
                seen += 1;
                let val = plain(e, "date1904").unwrap_or_else(|| "0".into());
                assert!(matches!(val.as_str(), "0" | "1" | "false" | "true"));
                assert_eq!(matches!(val.as_str(), "true" | "1"), modern);
                if i >= 9 {
                    assert_eq!(plain(e, "z:date1904"), Some(u8::from(!modern).to_string()));
                }
            }
        });
        assert_eq!(seen, 1);
        let mut b = open_sheet(&file);
        check(&b.wb);
        full(&mut b);
        check(&b.wb);
        assert_eq!(b.wb.sheet(0).value(3, 2), Value::Number(42.));
    }
}

// #266
#[test]
fn offline_links_keep_slots_cache_and_iferror_after_utf16_roundtrip() {
    let env = sandbox("xml12-offline");
    let base = env.path("model.xlsx");
    let source = env.path("Rates.xlsx");
    let mut rates = Book::new_blank();
    rates.sheet_mut(0).set(0, 0, number(28.));
    xlsx::save_atomic(&source, &rates).unwrap();
    let source_bytes = std::fs::read(&source).unwrap();
    let mut w = Book::new_blank();
    external(&mut w, 1, "Rates.xlsx", 28.);
    // The second workbook is deliberately absent. Only its local cache is valid.
    external(&mut w, 2, "FutureRates.xlsx", 72.);
    w.sheet_mut(0).set(0, 1, number(90.));
    for (c, form, cached) in [
        (0, "=IFERROR([1]Sheet1!A1,0)+B1", 118.),
        (2, "=[1]Sheet1!A1", 28.),
        (3, "=[2]Sheet1!A1", 72.),
    ] {
        w.sheet_mut(0).set(
            0,
            c,
            Cell {
                formula: Some(form.into()),
                value: Value::Number(cached),
            },
        );
    }
    xlsx::save_atomic(&base, &w).unwrap();
    let ex = "xl/externalLinks/externalLink1.xml";
    let rel = "xl/externalLinks/_rels/externalLink1.xml.rels";
    for (i, target) in ["", WB, WR, ex, rel].into_iter().enumerate() {
        for le in [true, false] {
            if i == 0 && !le {
                continue;
            }
            let file = env.path(&format!("offline-{i}-{le}.xlsx"));
            std::fs::copy(&base, &file).unwrap();
            if !target.is_empty() {
                let raw = part(&file, target);
                let body = raw.split_once("?>").map_or(raw.as_str(), |(_, body)| body);
                let enc = format!("\u{feff}<?xml version='1.0' encoding='UTF-16'?>{body}");
                let bytes: Vec<_> = enc
                    .encode_utf16()
                    .flat_map(|u| if le { u.to_le_bytes() } else { u.to_be_bytes() })
                    .collect();
                write_parts(&file, &[(target.into(), bytes)]).unwrap();
            }
            let check = |b: &Book, local: f64| {
                assert_eq!(b.links.len(), 2, "{target} LE={le}");
                for (idx, (name, value)) in [("Rates.xlsx", 28.), ("FutureRates.xlsx", 72.)]
                    .into_iter()
                    .enumerate()
                {
                    let link = &b.links[idx];
                    assert_eq!(link.index, idx + 1);
                    assert_eq!(link.file_name(), name);
                    assert_eq!(link.cache.get(&(0, 0, 0)), Some(&Value::Number(value)));
                    assert_eq!(b.sheet(0).value(0, 2 + idx as u32), Value::Number(value));
                }
                assert_eq!(b.sheet(0).value(0, 1), Value::Number(local));
                assert_eq!(b.sheet(0).value(0, 0), Value::Number(local + 28.));
            };
            assert_eq!(direct_value(&file, "A1").1.parse::<f64>().unwrap(), 118.);
            let mut a = open_sheet(&file);
            check(&a.wb, 90.);
            full(&mut a);
            check(&a.wb, 90.);
            type_here(&mut a, 0, 1, "98");
            check(&a.wb, 98.);
            commit(&mut a);
            drop(a);
            for (cell, amount) in [("A1", 126.), ("C1", 28.), ("D1", 72.)] {
                assert_eq!(direct_value(&file, cell).1.parse::<f64>().unwrap(), amount);
            }
            check(&xlsx::load(&file).unwrap(), 98.);
            let mut b = open_sheet(&file);
            check(&b.wb, 98.);
            full(&mut b);
            check(&b.wb, 98.);
            assert_eq!(std::fs::read(&source).unwrap(), source_bytes);
        }
    }
}

// #266: only the second offline source changes representation. F9 may replace the
// worksheet's original correct <v>72</v> before an ordinary B1 edit is saved.
#[test]
fn offline_link_266_f9_and_resave_read_only_native_values_from_the_second_part() {
    let env = sandbox("xml12-offline-values");
    let base = env.path("model.xlsx");
    let mut w = Book::new_blank();
    external(&mut w, 1, "Rates.xlsx", 28.);
    external(&mut w, 2, "FutureRates.xlsx", 72.);
    w.sheet_mut(0).set(0, 1, number(90.));
    for (col, formula, value) in [
        (0, "=IFERROR([1]Sheet1!A1,0)+B1", 118.),
        (2, "=[1]Sheet1!A1", 28.),
        (3, "=[2]Sheet1!A1", 72.),
    ] {
        w.sheet_mut(0).set(0, col, Cell {
            formula: Some(formula.into()),
            value: Value::Number(value),
        });
    }
    xlsx::save_atomic(&base, &w).unwrap();
    let target = "xl/externalLinks/externalLink2.xml";
    let original = part(&base, target);
    assert_eq!(original.matches("<v>72</v>").count(), 1);
    assert_eq!(original.matches("</externalLink>").count(), 1);
    let extension = r#"<extLst><ext uri="urn:other"><v:sheetData xmlns:v="urn:vendor" sheetId="0"><v:cell r="A1"><v:v>999</v:v></v:cell></v:sheetData></ext></extLst>"#;
    let mut rows = Vec::new();
    for (name, body, suffix) in [
        ("plain", "72", ""),
        ("cdata", "<![CDATA[72]]>", ""),
        ("extension", "72", extension),
        ("mixed", "7<!--interrupted--><![CDATA[2]]>", extension),
    ] {
        let file = env.path(&format!("offline-{name}.xlsx"));
        std::fs::copy(&base, &file).unwrap();
        let raw = original
            .replace("<v>72</v>", &format!("<v>{body}</v>"))
            .replace("</externalLink>", &format!("{suffix}</externalLink>"));
        if name == "mixed" {
            let body = raw.split_once("?>").map_or(raw.as_str(), |(_, body)| body);
            let bytes = format!("\u{feff}<?xml version='1.0' encoding='UTF-16'?>{body}")
                .encode_utf16()
                .flat_map(u16::to_be_bytes)
                .collect();
            write_parts(&file, &[(target.into(), bytes)]).unwrap();
        } else {
            write(&file, target, &raw);
        }
        let untouched = read_part_file(&file, target).unwrap();
        if name == "mixed" {
            assert!(untouched.starts_with(&[0xfe, 0xff]));
        }
        assert!(part(&file, target).contains(&format!("<v>{body}</v>")));
        assert!(part(&file, target).contains(&format!("{suffix}</externalLink>")));
        assert_eq!(direct_value(&file, "D1").1, "72");
        let mut a = open_sheet(&file);
        assert_eq!(a.wb.links.len(), 2);
        assert_eq!(a.wb.links[1].file_name(), "FutureRates.xlsx");
        let cache = a.wb.links[1].cache.get(&(0, 0, 0)).cloned();
        full(&mut a);
        let forced = a.wb.sheet(0).value(0, 3);
        type_here(&mut a, 0, 1, "98");
        commit(&mut a);
        drop(a);
        assert_eq!(direct_value(&file, "A1").1, "126");
        assert_eq!(direct_value(&file, "C1").1, "28");
        assert_eq!(read_part_file(&file, target).unwrap(), untouched, "{name}");
        let (kind, disk) = direct_value(&file, "D1");
        assert!(kind.as_deref().is_none_or(|t| t == "n"), "{kind:?}");
        let mut b = open_sheet(&file);
        assert_eq!(b.wb.sheet(0).value(0, 1), Value::Number(98.));
        let reopened = b.wb.sheet(0).value(0, 3);
        full(&mut b);
        assert_eq!(b.wb.sheet(0).value(0, 2), Value::Number(28.));
        rows.push((name, cache, forced, disk, reopened, b.wb.sheet(0).value(0, 3)));
    }
    eprintln!("case, link A1, F9 D1, disk D1, reopened D1, F9 D1 = {rows:?}");
    let expected: Vec<_> = ["plain", "cdata", "extension", "mixed"].into_iter().map(|name| {
        let amount = Value::Number(72.);
        (name, Some(amount.clone()), amount.clone(), "72".to_owned(), amount.clone(), amount)
    }).collect();
    assert_eq!(rows, expected, "case, link A1, F9 D1, disk D1, reopened D1, F9 D1");
    assert!(!env.path("FutureRates.xlsx").exists());
}

// #1312
#[test]
fn live_chart_with_ampersand_keeps_its_own_amounts_after_modal_and_ctrl_s() {
    use egui::{Event, Key, Modifiers};
    use sheetcore::charts::{Chart, ChartKind, Series};
    let env = sandbox("xml12-chart");
    for action in ["cell", "lock", "same", "title"] {
        let path = env.path(&format!("chart-{action}.xlsx"));
        let mut b = Book::new_blank();
        for (name, start) in [("R&D", 11.), ("RD", 99.)] {
            let mut data = sheetcore::Sheet::new(name);
            for i in 0..3 {
                data.set(i + 1, 0, text(["X", "Y", "Z"][i as usize]));
                data.set(i + 1, 1, number(start + i as f64));
            }
            b.sheets.push(data);
        }
        b.sheets[0].charts.push(Chart {
            kind: ChartKind::Column,
            title: "A&B".into(),
            series: vec![Series {
                val_ref: "'R&D'!$B$2:$B$4".into(),
                cat_ref: "'R&D'!$A$2:$A$4".into(),
                vals: vec![11., 12., 13.],
                cats: ["X", "Y", "Z"].map(str::to_owned).into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        b.sheets[0].charts_dirty = true;
        xlsx::save_atomic(&path, &b).unwrap();
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut a = open_sheet(&path);
        a.app.my_name = "Test".to_owned();
        a.app.prefs.user_name = "Test".to_owned();
        a.app.prefs.name_onboarded = true;
        let mut t = 0.;
        let mut frame = |a: &mut SheetApp, events: Vec<Event>| {
            t += 0.025;
            let modifiers = if let Some(Event::Key { modifiers, .. }) = events.first() {
                *modifiers
            } else {
                Modifiers::NONE
            };
            let raw = egui::RawInput {
                time: Some(t),
                modifiers,
                events,
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1560., 1020.),
                )),
                ..Default::default()
            };
            let mut f = eframe::Frame::_new_kittest();
            ctx.run(raw, |ctx| eframe::App::update(a, ctx, &mut f))
        };
        let check = |w: &Book| {
            let s = &w.sheet(0).charts[0].series[0];
            assert_eq!(s.val_ref, "'R&D'!$B$2:$B$4");
            assert_eq!(s.cat_ref, "'R&D'!$A$2:$A$4");
            assert_eq!(s.vals, [11., 12., 13.]);
            assert_eq!(w.sheet(2).value(1, 1), Value::Number(99.));
        };
        for _ in 0..7 {
            let _ = frame(&mut a, vec![]);
        }
        assert_eq!(a.wb.sheet(0).charts[0].title, "A&B");
        a.sync_live_charts();
        check(&a.wb);
        // The same-title case does not require an unchanged title to create history.
        if matches!(action, "cell" | "same") {
            type_here(&mut a, 8, 3, "777");
        }
        let old_lock = a.wb.sheet(0).charts[0].lock_aspect;
        if action != "cell" {
            a.set_canvas_focus(crate::app_state::CanvasFocus::Chart(0));
            if action == "lock" {
                assert!(a.set_chart_lock_aspect(0, !old_lock));
            } else {
                a.apply_chart_ctx_action(0, crate::chart_ctx_menu::ChartCtxAction::EditTitleModal);
                for _ in 0..9 {
                    let _ = frame(&mut a, vec![]);
                }
                assert!(a.chart_studio.inline_title_modal.is_some());
                if action == "title" {
                    let _ = frame(&mut a, vec![Event::Text(" revised".into())]);
                }
                let out = frame(&mut a, vec![]);
                let ok = out
                    .shapes
                    .iter()
                    .filter_map(|item| match &item.shape {
                        egui::Shape::Text(text) if matches!(text.galley.text(), "确定" | "OK") => {
                            Some(text.pos + text.galley.size() * 0.5)
                        }
                        _ => None,
                    })
                    .last()
                    .expect("title dialog OK");
                let _ = frame(&mut a, vec![Event::PointerMoved(ok)]);
                for pressed in [true, false] {
                    let _ = frame(
                        &mut a,
                        vec![
                            Event::PointerMoved(ok),
                            Event::PointerButton {
                                pos: ok,
                                pressed,
                                button: egui::PointerButton::Primary,
                                modifiers: Modifiers::NONE,
                            },
                        ],
                    );
                }
                assert!(a.chart_studio.inline_title_modal.is_none());
            }
        }
        for _ in 0..6 {
            let _ = frame(&mut a, vec![]);
        }
        let title = a.wb.sheet(0).charts[0].title.clone();
        if action == "title" {
            assert!(title.contains("revised"));
        } else {
            assert_eq!(title, "A&B");
        }
        check(&a.wb);
        assert!(a.wb.dirty);
        let save = |pressed| Event::Key {
            key: Key::S,
            physical_key: Some(Key::S),
            pressed,
            repeat: false,
            modifiers: Modifiers::CTRL | Modifiers::COMMAND,
        };
        let _ = frame(&mut a, vec![save(true), save(false)]);
        wait_save(&mut a);
        assert!(!a.wb.dirty, "{}", a.status);
        drop(a);
        let mut back = open_sheet(&path);
        check(&back.wb);
        let chart = &back.wb.sheet(0).charts[0];
        assert_eq!(chart.title, title);
        assert_eq!(chart.lock_aspect, old_lock ^ (action == "lock"));
        if matches!(action, "cell" | "same") {
            assert_eq!(back.wb.sheet(0).value(8, 3), Value::Number(777.));
        }
        back.sync_live_charts();
        check(&back.wb);
    }
}

// #417
#[test]
fn clean_copy_only_removes_the_native_marker_and_never_changes_the_source_file() {
    use sheetcore::external::{Kind, Source};
    const CP: &str = "http://schemas.openxmlformats.org/officeDocument/2006/custom-properties";
    const VT: &str = "http://schemas.openxmlformats.org/officeDocument/2006/docPropsVTypes";
    const CUSTOM: &str = "docProps/custom.xml";
    const MARK: &str = sheetcore::audit::AUDIT_CUSTOM_PROP_NAME;
    let env = sandbox("xml12-client-tag");
    for (i, (p, q, other, keep_source)) in [
        ("", "", false, false),
        ("p:", "", false, false),
        ("", "q:", false, false),
        ("p:", "q:", false, false),
        ("p:", "q:", true, false),
        ("p:", "q:", true, true),
    ]
    .into_iter()
    .enumerate()
    {
        let original = env.path(&format!("customer{i}.xlsx"));
        let copy = env.path(&format!("client{i}.xlsx"));
        let mut w = Book::new_blank();
        w.sheet_mut(0).set(0, 0, number(98.));
        xlsx::save_atomic(&original, &w).unwrap();
        let src = Source {
            name: "_sc_src_1".into(),
            kind: Kind::Csv {
                path: "ledger.csv".into(),
                delim: ',',
                header: true,
            },
            at: (0, 0),
            target_sheet: Some("Sheet1".into()),
            rows: 1,
            cols: 1,
            csv_opts: None,
        };
        sheetcore::external::write_sources(&original, std::slice::from_ref(&src)).unwrap();
        let prev = part(&original, CUSTOM);
        let source = if keep_source {
            let start = prev.find("<property ").unwrap();
            let end = prev.find("</property>").unwrap() + "</property>".len();
            &prev[start..end]
        } else {
            ""
        };
        let extra = if other {
            r#"<v:property name="_sc_audit_meta">keep-foreign</v:property>"#
        } else {
            ""
        };
        let shadow = if other { r#"v:name="_sc_audit_meta" "# } else { "" };
        let fmt = "{D5CDD505-2E9C-101B-9397-08002B2CF9AE}";
        let client = format!(
            r#"<{q}property fmtid="{fmt}" pid="7" {shadow}name="ClientTag"><vt:lpwstr>QC</vt:lpwstr></{q}property>"#
        );
        let original_part = format!(
            r#"<Properties xmlns="{CP}" xmlns:p="{CP}" xmlns:q="{CP}" xmlns:vt="{VT}" xmlns:v="urn:other"><{p}property fmtid="{fmt}" pid="8" name="{MARK}"><vt:lpwstr>Marker</vt:lpwstr></{p}property>{client}{extra}{source}</Properties>"#
        );
        write(&original, CUSTOM, &original_part);
        let before = std::fs::read(&original).unwrap();
        let mut a = open_sheet(&original);
        a.export_clean_copy_to_path(copy.clone(), true);
        assert!(
            matches!(a.dialogs.review.audit_archive_msg.as_ref(), Some((true, _))),
            "{}",
            a.status
        );
        assert_eq!(std::fs::read(&original).unwrap(), before);
        let out = part(&copy, CUSTOM);
        assert!(out.contains(&client) && out.contains(extra), "{out}");
        let mut rd = quick_xml::NsReader::from_str(&out);
        let mut names = Vec::new();
        let mut depth = 0usize;
        loop {
            use quick_xml::{
                events::Event,
                name::{Namespace, ResolveResult},
            };
            let (ns, ev) = rd.read_resolved_event().unwrap();
            match &ev {
                Event::Start(tag) | Event::Empty(tag) => {
                    if depth == 1
                        && tag.local_name().as_ref() == "property"
                        && ns == ResolveResult::Bound(Namespace(CP))
                    {
                        names.push(plain(tag, "name").unwrap());
                    }
                    depth += usize::from(matches!(ev, Event::Start(_)));
                }
                Event::End(_) => depth -= 1,
                Event::Eof => break,
                _ => {}
            }
        }
        names.sort_unstable();
        let mut expected = vec!["ClientTag"];
        if keep_source {
            expected.push("_sc_src_1");
        }
        assert_eq!(names, expected);
        let copy = xlsx::load(&copy).unwrap();
        assert_eq!(copy.sheet(0).value(0, 0), Value::Number(98.));
        if keep_source {
            assert_eq!(copy.sources, [src]);
        }
    }
}

fn seed_order(
    file: &Path,
    link: bool,
    group: bool,
    existing_name: bool,
    existing_calc: bool,
    recovery: bool,
) {
    let mut w = Book::new_blank();
    w.sheet_mut(0).set(0, 0, number(17.));
    if link {
        external(&mut w, 1, "LocalRateSource.xlsx", 17.);
        w.sheet_mut(0).set(
            0,
            1,
            Cell {
                formula: Some("=[1]Sheet1!A1".into()),
                value: Value::Number(17.),
            },
        );
    }
    if existing_name {
        w.names.push(("ExistingRate".into(), None, "Sheet1!$A$1".into()));
        w.names_dirty = true;
    }
    xlsx::save_atomic(file, &w).unwrap();
    let mut src = part(file, WB);
    if !existing_calc {
        let at = src.find("<calcPr ").unwrap();
        let end = at + src[at..].find("/>").unwrap() + 2;
        src.replace_range(at..end, "");
    }
    if group {
        src = src.replacen("</sheets>",
            r#"</sheets><functionGroups builtInGroupCount="16"><functionGroup name="Totals"/></functionGroups>"#, 1);
    }
    if recovery {
        let at = src.find("<extLst").unwrap();
        src.insert_str(at, r#"<fileRecoveryPr autoRecover="1"/>"#);
    }
    check_order(&src, link, group, existing_name, existing_calc, recovery);
    write(file, WB, &src);
}

fn check_order(raw: &str, link: bool, group: bool, named: bool, calc: bool, recovery: bool) {
    // Unknown nodes neither satisfy a required slot nor choose where to splice.
    let wanted = [
        ("sheets", true),
        ("functionGroups", group),
        ("externalReferences", link),
        ("definedNames", named),
        ("calcPr", calc),
        ("fileRecoveryPr", recovery),
        ("extLst", true),
    ];
    let actual: Vec<_> = children(raw, "workbook")
        .into_iter()
        .filter(|key| wanted.iter().any(|(n, _)| *n == key.as_str()))
        .collect();
    let expected: Vec<_> = wanted
        .into_iter()
        .filter_map(|(n, keep)| keep.then_some(n))
        .collect();
    assert_eq!(actual, expected, "{raw}");
}

fn add_name(a: &mut SheetApp) {
    a.sel = (0, 0);
    a.sel_end = a.sel;
    a.editor.name_buf = "NewRate".into();
    a.goto_name();
    assert!(a.wb.names.iter().any(|(name, _, _)| name == "NewRate"));
}

// #256
#[test]
fn calc_settings_precede_recovery_and_extensions_on_first_write() {
    let env = sandbox("xml12-calc");
    for (i, (manual, iterate, existing, recovery)) in [
        (true, false, false, false),
        (true, false, true, false),
        (false, true, false, false),
        (true, true, false, true),
    ]
    .into_iter()
    .enumerate()
    {
        let path = env.path(&format!("calc{i}.xlsx"));
        seed_order(&path, false, false, false, existing, recovery);
        if iterate {
            let mut b = xlsx::load(&path).unwrap();
            b.calc_manual = manual;
            b.calc_iterate = true;
            b.dirty = true;
            xlsx::save_atomic(&path, &b).unwrap();
        } else {
            let mut a = open_sheet(&path);
            a.ribbon_action("CalcManual", &egui::Context::default());
            assert!(a.wb.calc_manual);
            commit(&mut a);
        }
        check_order(&part(&path, WB), false, false, false, true, recovery);
        let b = open_sheet(&path);
        assert_eq!((b.wb.calc_manual, b.wb.calc_iterate), (manual, iterate));
    }
}

// #280
#[test]
fn first_name_follows_function_groups_and_links_and_leaves_existing_name() {
    let env = sandbox("xml12-name");
    for (i, (link, group, old)) in [
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (true, false, true),
        (false, true, true),
        (true, true, false),
    ]
    .into_iter()
    .enumerate()
    {
        let path = env.path(&format!("name{i}.xlsx"));
        seed_order(&path, link, group, old, true, false);
        let mut a = open_sheet(&path);
        add_name(&mut a);
        commit(&mut a);
        drop(a);
        check_order(&part(&path, WB), link, group, true, true, false);
        let b = open_sheet(&path);
        let names = &b.wb.names;
        assert_eq!(names.iter().filter(|(n, _, _)| n == "NewRate").count(), 1);
        assert_eq!(
            names.iter().filter(|(n, _, _)| n == "ExistingRate").count(),
            usize::from(old)
        );
        assert_eq!(b.wb.links.len(), usize::from(link));
        if link {
            assert_eq!(b.wb.sheet(0).value(0, 1), Value::Number(17.));
        }
    }
}

// #256 #280
#[test]
fn successive_name_and_manual_saves_obey_one_workbook_order_in_both_directions() {
    let env = sandbox("xml12-both");
    for first_name in [true, false] {
        let path = env.path(&format!("both-{first_name}.xlsx"));
        seed_order(&path, true, true, false, false, true);
        let mut a = open_sheet(&path);
        for name in [first_name, !first_name] {
            if name {
                add_name(&mut a);
            } else {
                a.ribbon_action("CalcManual", &egui::Context::default());
            }
            commit(&mut a);
            let xml = part(&path, WB);
            check_order(
                &xml,
                true,
                true,
                first_name || name,
                !first_name || !name || children(&xml, "workbook").iter().any(|n| n == "calcPr"),
                true,
            );
        }
        drop(a);
        let b = open_sheet(&path);
        assert!(b.wb.calc_manual);
        assert_eq!(b.wb.names.iter().filter(|(n, _, _)| n == "NewRate").count(), 1);
        assert_eq!(b.wb.links.len(), 1);
    }
}

fn save_copy(a: &mut SheetApp, env: &TestEnv, path: &Path) {
    assert!(!path.exists());
    env.sc("SC_SAVE_AS", path.to_str().unwrap());
    settle(a);
    a.save(true);
    wait_save(a);
    assert!(path.is_file() && !a.wb.dirty, "{}", a.status);
}

fn row_source(w: &Book, file: &Path, rows: &str, extent: &str) {
    xlsx::save_atomic(file, w).unwrap();
    let raw = part(file, WS);
    let (pre, body) = raw.split_once("<sheetData>").unwrap();
    let (_, tail) = body.split_once("</sheetData>").unwrap();
    let mut out = format!("{pre}<sheetData>{rows}</sheetData>{tail}");
    if let Some(at) = out.find("<dimension ") {
        let end = at + out[at..].find("/>").unwrap() + 2;
        out.replace_range(at..end, &format!(r#"<dimension ref="{extent}"/>"#));
    }
    write(file, WS, &out);
}

// #19
#[test]
fn empty_row_consumes_one_style_address_in_normal_and_fallback_loads() {
    let env = sandbox("xml12-style");
    let mut seed = Book::new_blank();
    let st = seed.styles.intern(sheetcore::style::CellStyle {
        format: "0.00".into(),
        bold: true,
        ..Default::default()
    });
    seed.sheet_mut(0).set(0, 0, number(42.));
    seed.sheet_mut(0).set_style(0, 0, st);
    let temp = env.path("styles.xlsx");
    xlsx::save_atomic(&temp, &seed).unwrap();
    let raw = part(&temp, WS);
    let mut sid = None;
    visit(&raw, |path, e| {
        if path == ["worksheet", "sheetData", "row"] && plain(e, "r").as_deref() == Some("A1") {
            sid = plain(e, "s");
        }
    });
    let sid: u16 = sid.unwrap().parse().unwrap();
    let check = |b: &Book| {
        let s = b.sheet(0);
        assert_eq!(s.value(3, 0), Value::Empty);
        assert_ne!(b.styles.get(s.style_of(3, 0)).format, "0.00");
        assert_eq!(s.value(4, 0), Value::Number(42.));
        assert_eq!(b.styles.get(s.style_of(4, 0)).format, "0.00");
        assert_eq!(b.display_cell(0, 4, 0), "42.00");
    };
    for (i, (empty, row, cell)) in [
        (r#"<row r="4"/>"#, "", ""),
        (r#"<row r="4"></row>"#, "", ""),
        (r#"<row r="4"/>"#, r#" r="5""#, ""),
        (r#"<row r="4"/>"#, "", r#" r="A5""#),
    ]
    .into_iter()
    .enumerate()
    {
        for fallback in [false, true] {
            let path = env.path(&format!("style{i}-{fallback}.xlsx"));
            let data = format!(r#"{empty}<row{row}><c{cell} s="{sid}"><v>42</v></c></row>"#);
            row_source(&seed, &path, &data, "A4:A5");
            if fallback {
                // Same diagnostic path as f24_fallback_open_matches_fast_path_styles_and_dxfs.
                // The target is still the sheet part in this generated ZIP. No URI is introduced.
                let rel = part(&path, WR);
                let test_rel = rel.replacen(
                    "relationships/worksheet\"",
                    "relationships/worksheet\" TargetMode=\"External\"",
                    1,
                );
                assert_ne!(test_rel, rel);
                write(&path, WR, &test_rel);
            }
            let input = std::fs::read(&path).unwrap();
            let mut a = open_sheet(&path);
            check(&a.wb);
            type_here(&mut a, 7, 1, "=A5*2");
            assert_eq!(a.wb.sheet(0).value(7, 1), Value::Number(84.));
            let out = env.path(&format!("style-copy{i}-{fallback}.xlsx"));
            if fallback {
                // F24 uses a deliberately non-internal worksheet relationship.
                // The save validator must reject it even though read recovery succeeded.
                full(&mut a);
                check(&a.wb);
                assert_eq!(a.wb.sheet(0).value(7, 1), Value::Number(84.));
                env.sc("SC_SAVE_AS", out.to_str().unwrap());
                a.save(true);
                wait_save(&mut a);
                assert!(a.status.contains("缺少有效的内部关系"), "{}", a.status);
                assert!(a.wb.dirty && !a.has_pending_save() && !out.exists());
                assert_eq!(a.wb.sheet(0).value(7, 1), Value::Number(84.));
                assert_eq!(std::fs::read(&path).unwrap(), input);
                continue;
            }
            save_copy(&mut a, &env, &out);
            drop(a);
            assert_eq!(std::fs::read(&path).unwrap(), input);
            let mut b = open_sheet(&out);
            check(&b.wb);
            full(&mut b);
            check(&b.wb);
            assert_eq!(b.wb.sheet(0).value(7, 1), Value::Number(84.));
        }
    }
}

// #217
#[test]
fn implicit_first_row_keeps_height_and_outline_after_b1_edit_and_copy() {
    let env = sandbox("xml12-row-layout");
    let extension = r#" xmlns:v="urn:example" v:hint='a"b'"#;
    for (case, (explicit, spans, vendor)) in [
        (false, "", ""),
        (true, "", ""),
        (false, "", extension),
        (false, " spans='1:2'", extension),
        (true, " spans='1:2'", extension),
    ]
    .into_iter()
    .enumerate()
    {
        for mode in ["unmodified", "save", "copy"] {
            let input = env.path(&format!("layout-{mode}-{case}.xlsx"));
            let output = env.path(&format!("out-{mode}-{case}.xlsx"));
            let mut w = Book::new_blank();
            w.sheet_mut(0).set(0, 0, number(7.));
            let addr = if explicit { r#" r="1""# } else { "" };
            let rows = format!(
                r#"<row{addr}{spans} ht="39" customHeight="1" outlineLevel="2"{vendor}><c r="A1"><v>7</v></c><c r="B1"><v>8</v></c></row><row r="2" ht="33" customHeight="1" outlineLevel="1"><c r="A2"><v>2</v></c></row>"#
            );
            row_source(&w, &input, &rows, "A1:B2");
            let check = |b: &Book, expected| {
                let s = b.sheet(0);
                assert_eq!([s.rows.size(0), s.rows.size(1)], [52., 44.]);
                assert_eq!([0, 1].map(|r| s.row_levels.get(&r).copied()), [Some(2), Some(1)]);
                assert_eq!(s.value(0, 1), Value::Number(expected));
                assert_eq!(s.value(1, 0), Value::Number(2.));
            };
            let original = std::fs::read(&input).unwrap();
            let mut a = open_sheet(&input);
            check(&a.wb, 8.);
            if mode != "unmodified" {
                type_here(&mut a, 0, 1, "31");
            }
            let want = if mode == "unmodified" { 8. } else { 31. };
            check(&a.wb, want);
            let file = if mode == "save" {
                commit(&mut a);
                &input
            } else {
                save_copy(&mut a, &env, &output);
                assert_eq!(std::fs::read(&input).unwrap(), original);
                &output
            };
            drop(a);
            let raw = part(file, WS);
            if !vendor.is_empty() {
                assert!(
                    raw.contains(extension),
                    "row extension changed in case {case} {mode}"
                );
            }
            let mut observed = vec![];
            visit(&raw, |path, e| {
                if path == ["worksheet", "sheetData"] && e.local_name().as_ref() == "row" {
                    let height = plain(e, "ht").unwrap().parse::<f64>().unwrap();
                    observed.push((height, plain(e, "outlineLevel").unwrap()));
                }
            });
            assert_eq!(observed, [(39., "2".to_owned()), (33., "1".to_owned())]);
            check(&open_sheet(file).wb, want);
        }
    }
}

fn with_sst(file: &Path, sst: &str) {
    let mut w = Book::new_blank();
    w.sheet_mut(0).set(0, 0, number(17.));
    xlsx::save_atomic(file, &w).unwrap();
    let mut list = vec![(SST.into(), sst.as_bytes().to_vec())];
    if read_part_file(file, SST).is_none() {
        let rel = part(file, WR);
        let ct = part(file, "[Content_Types].xml");
        assert!(rel.contains("</Relationships>") && ct.contains("</Types>"));
        let rel = rel.replacen("</Relationships>",
            r#"<Relationship Id="rId98" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings" Target="sharedStrings.xml"/></Relationships>"#, 1);
        let ct = ct.replacen("</Types>",
            r#"<Override PartName="/xl/sharedStrings.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml"/></Types>"#, 1);
        list.push((WR.into(), rel.into_bytes()));
        list.push(("[Content_Types].xml".into(), ct.into_bytes()));
    }
    write_parts(file, &list).unwrap();
}

// #229
#[test]
fn new_and_reused_quoted_strings_precede_the_real_sst_extension() {
    let env = sandbox("xml12-sst-order");
    let ctx = egui::Context::default();
    for (i, (prefix, mode)) in [
        ("", "add"),
        ("s:", "add"),
        ("s:", "reuse"),
        ("", "bold"),
        ("", "foreign"),
        ("", "empty"),
        ("s:", "none"),
    ]
    .into_iter()
    .enumerate()
    {
        let file = env.path(&format!("order{i}.xlsx"));
        let p = prefix;
        let head = format!(
            r#"<{p}sst xmlns="{NS}" xmlns:s="{NS}" xmlns:v="urn:other" xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006" mc:Ignorable="v""#
        );
        let ext = format!(
            r#"<{p}extLst><{p}ext uri="{{AF914B29-E113-4117-8E15-F3A386E77E88}}"><v:info units="cases"/></{p}ext></{p}extLst>"#
        );
        let foreign = r#"<v:extLst><v:si><v:t>NotASlot</v:t></v:si></v:extLst>"#;
        let old = format!("<{p}si><{p}t>Old</{p}t></{p}si>");
        let mut before = if mode == "foreign" {
            foreign.to_owned()
        } else {
            String::new()
        };
        before.push_str(&old);
        if mode != "none" {
            before.push_str(&ext);
        }
        let opaque = r#"v:count='12' v:unit='a"b'"#;
        let original = match mode {
            "foreign" => format!(
                "\u{feff}<!--keep-->{head} count='1' {opaque} uniqueCount='1'>{before}</{p}sst   ><!--tail-->"
            ),
            "empty" => format!("{head}/>"),
            _ => format!("{head}>{before}</{p}sst>"),
        };
        with_sst(&file, &original);
        let mut a = open_sheet(&file);
        let value = if mode == "reuse" { "Old" } else { "New" };
        if mode == "bold" {
            type_here(&mut a, 0, 0, value);
            a.sel = (0, 0);
            a.sel_end = a.sel;
            a.ribbon_action("Bold", &ctx);
            assert!(a.wb.styles.get(a.wb.sheet(0).style_of(0, 0)).bold);
        } else {
            type_here(&mut a, 0, 0, &format!("'{value}"));
            assert!(a.wb.styles.quote_of(a.wb.sheet(0).style_of(0, 0)));
        }
        commit(&mut a);
        let check = || {
            let saved = part(&file, SST);
            let mut expected = vec!["si"];
            if !matches!(mode, "empty" | "reuse" | "bold") {
                expected.push("si");
            }
            if mode != "empty" && mode != "none" {
                expected.push("extLst");
            }
            assert_eq!(children(&saved, "sst"), expected, "{mode} {saved}");
            if mode != "empty" {
                assert!(saved.contains(&old));
            }
            if mode != "empty" && mode != "none" {
                assert!(saved.contains(&ext));
            }
            if mode == "foreign" {
                assert!(saved.starts_with("\u{feff}<!--keep-->") && saved.ends_with("<!--tail-->"));
                assert!(saved.contains(foreign) && saved.contains(opaque));
                visit(&saved, |path, e| {
                    if path.is_empty() {
                        assert!(plain(e, "count").is_none() && plain(e, "uniqueCount").is_none());
                    }
                });
            }
            if matches!(mode, "reuse" | "bold") {
                assert_eq!(saved, original);
            }
            if mode != "bold" {
                let slot = if matches!(mode, "reuse" | "empty") {
                    "0"
                } else {
                    "1"
                };
                assert_eq!(direct_value(&file, "A1"), (Some("s".into()), slot.into()));
            } else {
                assert!(part(&file, WS).contains(r#"t="inlineStr""#));
            }
            assert_eq!(
                xlsx::load(&file).unwrap().sheet(0).value(0, 0),
                Value::Text(value.into())
            );
        };
        check();
        if mode == "add" {
            let slots = part(&file, SST);
            type_here(&mut a, 1, 0, "'New");
            commit(&mut a);
            check();
            // Subsequent edits take the delta path, which emits an inline string.
            assert_eq!(part(&file, SST), slots);
            let mut kind = Vec::new();
            visit(&part(&file, WS), |path, e| {
                if path == ["worksheet", "sheetData", "row"] && plain(e, "r").as_deref() == Some("A2") {
                    kind.push(plain(e, "t").unwrap());
                }
            });
            assert_eq!(kind, ["inlineStr"]);
            let b = xlsx::load(&file).unwrap();
            assert_eq!(b.sheet(0).value(1, 0), Value::Text("New".into()));
            assert!(b.styles.quote_of(b.sheet(0).style_of(1, 0)));
        }
        drop(a);
        assert_eq!(
            open_sheet(&file).wb.sheet(0).value(0, 0),
            Value::Text(value.into())
        );
    }
}

// #230
#[test]
fn replacement_text_is_not_an_unpaired_sst_unit_after_save_and_full_calc() {
    let env = sandbox("xml12-sst-unit");
    for (i, (old, typed, slot)) in [
        ("_xD83D_", "\u{fffd}", 1),
        ("_xD83D__xDE80_", "🚀", 0),
        ("\u{fffd}", "\u{fffd}", 0),
        ("_xD83D__xDE80_", "\u{fffd}", 1),
        ("_x005F_xD83D_", "\u{fffd}", 1),
    ]
    .into_iter()
    .enumerate()
    {
        for quoted in [true, false] {
            let path = env.path(&format!("unit{i}-{quoted}.xlsx"));
            let old_xml = format!("<si><t>{old}</t></si>");
            with_sst(&path, &format!(r#"<sst xmlns="{NS}">{old_xml}</sst>"#));
            let mut a = open_sheet(&path);
            type_here(&mut a, 0, 0, &format!("{}{typed}", if quoted { "'" } else { "" }));
            type_here(&mut a, 0, 1, "=UNICODE(A1)");
            type_here(&mut a, 0, 2, &format!(r#"=IF(A1="{typed}",100,50)"#));
            type_here(&mut a, 0, 3, &format!(r#"=EXACT(A1,"{typed}")"#));
            let code = typed.chars().next().unwrap() as u32 as f64;
            let check = |w: &Book| {
                let s = w.sheet(0);
                let Value::Text(txt) = s.value(0, 0) else {
                    panic!("missing text")
                };
                assert!(txt.unpaired_units().is_none(), "case {i} quoted={quoted}");
                assert_eq!(s.value(0, 0), Value::Text(typed.into()));
                assert_eq!(s.value(0, 1), Value::Number(code));
                assert_eq!(s.value(0, 2), Value::Number(100.));
                assert_eq!(s.value(0, 3), Value::Bool(true));
            };
            full(&mut a);
            check(&a.wb);
            commit(&mut a);
            drop(a);
            let sst = part(&path, SST);
            assert!(sst.contains(&old_xml));
            if quoted {
                assert_eq!(direct_value(&path, "A1"), (Some("s".into()), slot.to_string()));
                assert_eq!(children(&sst, "sst").len(), slot + 1);
            } else {
                assert!(part(&path, WS).contains(r#"t="inlineStr""#));
            }
            for (addr, cache) in [("B1", code), ("C1", 100.), ("D1", 1.)] {
                assert_eq!(direct_value(&path, addr).1.parse::<f64>().unwrap(), cache);
            }
            let mut b = open_sheet(&path);
            check(&b.wb);
            full(&mut b);
            check(&b.wb);
        }
    }
}

// #269
#[test]
fn first_view_freeze_never_unbinds_the_second_views_d4_selection() {
    let env = sandbox("xml12-views");
    for (i, (action, closed)) in [
        ("cell", false),
        ("FreezeFirstColumn", false),
        ("Unfreeze", false),
        ("FreezeFirstColumn", true),
    ]
    .into_iter()
    .enumerate()
    {
        let path = env.path(&format!("view{i}.xlsx"));
        let mut w = Book::new_blank();
        w.sheet_mut(0).set(0, 0, number(17.));
        xlsx::save_atomic(&path, &w).unwrap();
        let raw = part(&path, WB);
        let books = raw.replacen("</bookViews>",
            r#"<workbookView xWindow="80" yWindow="90" windowWidth="24000" windowHeight="12000"/></bookViews>"#, 1);
        assert_ne!(books, raw);
        write(&path, WB, &books);
        let first = if closed {
            r#"<sheetView workbookViewId="0"/>"#
        } else {
            r#"<sheetView workbookViewId="0"><pane ySplit="1" topLeftCell="A2" activePane="bottomLeft" state="frozen"/><selection pane="bottomLeft" activeCell="A2" sqref="A2"/></sheetView>"#
        };
        let second = r#"<sheetView workbookViewId="1"><pane xSplit="2" topLeftCell="C1" activePane="topRight" state="frozen"/><selection pane="topRight" activeCell="D4" sqref="D4"/></sheetView>"#;
        let source = part(&path, WS);
        let (pre, body) = source.split_once("<sheetViews>").unwrap();
        let (_, tail) = body.split_once("</sheetViews>").unwrap();
        write(
            &path,
            WS,
            &format!("{pre}<sheetViews>{first}{second}</sheetViews>{tail}"),
        );
        let mut a = open_sheet(&path);
        let before = (!closed).then_some((1, 0));
        assert_eq!(a.wb.sheet(0).freeze, before);
        if action == "cell" {
            type_here(&mut a, 2, 1, "42");
        } else {
            a.ribbon_action(action, &egui::Context::default());
        }
        let expected = match action {
            "cell" => before,
            "Unfreeze" => None,
            _ => Some((0, 1)),
        };
        assert_eq!(a.wb.sheet(0).freeze, expected);
        commit(&mut a);
        drop(a);
        let out = part(&path, WS);
        assert!(out.contains(second), "{action} {out}");
        let mut ids = Vec::new();
        let mut panes = 0;
        visit(&out, |path, e| {
            if path == ["worksheet", "sheetViews"] && e.local_name().as_ref() == "sheetView" {
                ids.push(plain(e, "workbookViewId").unwrap());
            }
            if path == ["worksheet", "sheetViews", "sheetView"] && e.local_name().as_ref() == "pane" {
                panes += 1;
            }
        });
        assert_eq!(ids, ["0", "1"]);
        assert_eq!(panes, 1 + usize::from(expected.is_some()));
        let b = open_sheet(&path);
        assert_eq!(b.wb.sheet(0).freeze, expected);
        if action == "cell" {
            assert_eq!(b.wb.sheet(0).value(2, 1), Value::Number(42.));
        }
    }
}

// #1297
#[test]
fn sparkline_dialog_appends_h1_without_losing_either_namespace_alias() {
    use sheetcore::sparkline::{SparkKind, Sparkline};
    let env = sandbox("xml12-spark");
    let mut b = Book::new_blank();
    let sh = b.sheet_mut(0);
    for r in 0..2 {
        for c in 0..3 {
            sh.set(r, c, number((1 + r * 9) as f64 * [-1., 2., 3.][c as usize]));
        }
        sh.sparklines.push(Sparkline {
            r,
            c: 3,
            rect: (r, 0, r, 2),
            negative: true,
            high: true,
            ..Default::default()
        });
    }
    sh.sparklines_dirty = true;
    let check = |wb: &Book, extra: bool| {
        let mut actual: Vec<_> = wb
            .sheet(0)
            .sparklines
            .iter()
            .map(|s| ((s.r, s.c), s.rect))
            .collect();
        actual.sort_unstable();
        let mut want = vec![((0, 3), (0, 0, 0, 2)), ((1, 3), (1, 0, 1, 2))];
        if extra {
            want.insert(1, ((0, 7), (0, 0, 0, 2)));
        }
        assert_eq!(actual, want);
    };
    for mode in ["standard", "alias", "local"] {
        let path = env.path(&format!("spark-{mode}.xlsx"));
        xlsx::save_atomic(&path, &b).unwrap();
        let raw = part(&path, WS);
        let edited = match mode {
            "alias" => raw.replace("x14:", "v14:").replace("xmlns:x14", "xmlns:v14"),
            "local" => raw.replacen(
                "<xm:f>",
                r#"<xm:f xmlns:xm="http://schemas.microsoft.com/office/excel/2006/main">"#,
                1,
            ),
            _ => raw.clone(),
        };
        if mode != "standard" {
            assert_ne!(raw, edited);
        }
        write(&path, WS, &edited);
        let mut a = open_sheet(&path);
        check(&a.wb, false);
        type_here(&mut a, 0, 0, "48");
        commit(&mut a);
        check(&xlsx::load(&path).unwrap(), false);
        a.sel = (0, 0);
        a.sel_end = (0, 2);
        a.spark_open_create(SparkKind::Column);
        let mut dialog = a.dialogs.cell_sheet.spark_dlg.take().unwrap();
        dialog.location = "H1".into();
        assert_eq!(a.spark_commit(&dialog), Ok(1));
        check(&a.wb, true);
        commit(&mut a);
        drop(a);
        let out = part(&path, WS);
        for marker in [">D1<", ">D2<", ">H1<"] {
            assert_eq!(out.matches(marker).count(), 1, "{mode} {marker}");
        }
        let a = open_sheet(&path);
        check(&a.wb, true);
        assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number(48.));
    }
}

#[path = "xml13_ui.rs"]
mod xml13_ui;
