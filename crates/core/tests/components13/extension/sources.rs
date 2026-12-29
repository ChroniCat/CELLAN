//! Source metadata only. No importer, auto-refresh, network or file system source is used.
use super::*;
use sheetcore::external::{self, Kind, Source};

const ROOT: &str = "_rels/.rels";
const CANONICAL: &str = "docProps/custom.xml";
const OLD: &str = "xl/sheetcore/sources.xml";
const CUSTOM: &str = "http://schemas.openxmlformats.org/officeDocument/2006/custom-properties";
const VTYPE: &str = "http://schemas.openxmlformats.org/officeDocument/2006/docPropsVTypes";
const MIME: &str = "application/vnd.openxmlformats-officedocument.custom-properties+xml";
const TXT: &str = r#""CSV|ledger.csv|,|1|0|0|1|1""#;

fn template() -> Source {
    Source {
        name: "_sc_src_1".into(),
        kind: Kind::Csv {
            path: "ledger.csv".into(),
            delim: ',',
            header: true,
        },
        at: (0, 0),
        target_sheet: Some("Data".into()),
        rows: 1,
        cols: 1,
        csv_opts: None,
    }
}

fn seed(p: &Path, variant: &str) {
    let mut w = Workbook::new_blank();
    w.sheet_mut(0).name = "Data".into();
    w.sheet_mut(0).set(0, 0, number(15.));
    if variant == "props" {
        w.sources.push(template());
    }
    xlsx::save_atomic(p, &w).unwrap();
    match variant {
        "xml" => append_entry(
            p,
            OLD,
            format!(r#"<sources><source name="_sc_src_1">{TXT}</source></sources>"#).as_bytes(),
        )
        .unwrap(),
        "name" => {
            let body =
                format!(r#"<definedName name="_sc_src_2_2" localSheetId="0">{TXT}</definedName>"#);
            if xml(p, WB).contains("</definedNames>") {
                replace(p, WB, "</definedNames>", &format!("{body}</definedNames>"));
            } else {
                replace(
                    p,
                    WB,
                    "</sheets>",
                    &format!("</sheets><definedNames>{body}</definedNames>"),
                );
            }
        }
        "props" | "none" => (),
        _ => unreachable!(),
    }
}

fn confirm_sources(w: &Workbook, variant: &str) {
    assert_eq!(w.sheet(0).value(0, 0), Value::Number(15.));
    assert_eq!(w.sources.len(), 1, "{variant}");
    let src = &w.sources[0];
    assert_eq!(
        src.name,
        if variant == "name" {
            "_sc_src_2_2"
        } else {
            "_sc_src_1"
        }
    );
    assert_eq!(src.kind, template().kind);
    assert_eq!((src.rows, src.cols, src.at), (1, 1, (0, 0)));
}

#[test]
fn legacy_219_the_same_saved_source_list_is_read_from_both_supported_open_routes() {
    use sheetcore::crypto::{EncryptionSettings, encrypt};
    let dir = tempfile::tempdir().unwrap();
    for variant in ["props", "name", "xml"] {
        let p = dir.path().join(format!("base-{variant}.xlsx"));
        let copy = dir.path().join(format!("other-{variant}.xlsx"));
        seed(&p, variant);
        let plain = checked_load(&p);
        confirm_sources(&plain, variant);
        let settings = EncryptionSettings::new("synthetic-source-list-219");
        encrypt(&copy, &fs::read(&p).unwrap(), &settings).unwrap();
        let mut again = xlsx::load_with_password(&copy, &settings.password).unwrap();
        confirm_sources(&again, variant);
        assert_eq!(plain.sources, again.sources);
        again.sheet_mut(0).set(1, 1, number(22.));
        again.dirty = true;
        xlsx::save_atomic(&copy, &again).unwrap();
        let saved = xlsx::load_with_password(&copy, &settings.password).unwrap();
        assert_eq!(saved.sheet(0).value(1, 1), Value::Number(22.));
        assert_eq!(saved.sources, plain.sources);
    }
}

#[test]
fn legacy_325_clearing_sources_does_not_reactivate_an_older_list_on_the_next_save() {
    let dir = tempfile::tempdir().unwrap();
    for variant in ["props", "name", "xml"] {
        for clear in [false, true] {
            let p = dir.path().join(format!("{variant}-{clear}.xlsx"));
            seed(&p, variant);
            let mut w = checked_load(&p);
            confirm_sources(&w, variant);
            if clear {
                w.sources.clear();
            }
            for amount in [21., 22.] {
                w.sheet_mut(0).set(1, 1, number(amount));
                w.dirty = true;
                save(&p, &mut w);
                w = checked_load(&p);
                assert_eq!(w.sheet(0).value(1, 1), Value::Number(amount));
                if clear {
                    assert!(w.sources.is_empty(), "{variant} {amount}");
                    assert!(external::read_sources(&p).is_empty());
                    let raw = xml(&p, WB);
                    assert!(
                        !Document::parse(&raw)
                            .unwrap()
                            .descendants()
                            .any(|n| n.has_tag_name((NS, "definedName"))
                                && attr(n, "name") == Some("_sc_src_2_2"))
                    );
                    if let Some(b) = read_part_file(&p, OLD) {
                        assert!(!String::from_utf8(b).unwrap().contains("_sc_src_1"));
                    }
                } else {
                    confirm_sources(&w, variant);
                }
            }
        }
    }
}

#[test]
fn owner_169_updates_only_the_related_custom_properties_preserving_types_and_pids() {
    let dir = tempfile::tempdir().unwrap();
    for (target, orphan) in [
        (CANONICAL, false),
        ("docProps/vendor.xml", false),
        ("docProps/vendor.xml", true),
    ] {
        let p = dir
            .path()
            .join(format!("custom-{}-{orphan}.xlsx", target == CANONICAL));
        seed(&p, "none");
        let raw = format!(
            concat!(
                r#"<Properties xmlns="{ns}" xmlns:v="{vt}">"#,
                r#"<property fmtid="{{D5CDD505-2E9C-101B-9397-08002B2CF9AE}}" pid="2" name="Customer"><v:lpwstr>old metadata</v:lpwstr></property>"#,
                r#"<property fmtid="{{D5CDD505-2E9C-101B-9397-08002B2CF9AE}}" pid="3" name="Revision"><v:i4>42</v:i4></property></Properties>"#
            ),
            ns = CUSTOM,
            vt = VTYPE
        );
        let decoy = raw.replace("old metadata", "unrelated");
        assert!(read_part_file(&p, CANONICAL).is_none());
        append_entry(&p, target, raw.as_bytes()).unwrap();
        declare(&p, target, MIME);
        replace(
            &p,
            ROOT,
            "</Relationships>",
            &format!(
                r#"<Relationship Id="rId900" Type="{REL}/custom-properties" Target="{target}"/></Relationships>"#
            ),
        );
        if orphan {
            append_entry(&p, CANONICAL, decoy.as_bytes()).unwrap();
            declare(&p, CANONICAL, MIME);
        }
        let mut w = checked_load(&p);
        assert!(w.sources.is_empty());
        for (amount, present) in [(20., true), (21., false), (22., false)] {
            w.sources = if present { vec![template()] } else { vec![] };
            w.sheet_mut(0).set(1, 1, number(amount));
            w.dirty = true;
            save(&p, &mut w);
            let links = xml(&p, ROOT);
            let doc = Document::parse(&links).unwrap();
            let kind = format!("{REL}/custom-properties");
            let r = one(
                doc.root_element().children().filter(|e| {
                    e.has_tag_name((PKG, "Relationship")) && attr(*e, "Type") == Some(kind.as_str())
                }),
                "custom-properties",
            );
            assert_eq!(attr(r, "Target").unwrap().trim_start_matches('/'), target);
            check_type(&p, target, MIME);
            if orphan {
                assert_eq!(xml(&p, CANONICAL), decoy);
            }
            let body = xml(&p, target);
            let props = Document::parse(&body).unwrap();
            let base = props.root_element();
            for (name, pid, typ, value) in [
                ("Customer", "2", "lpwstr", "old metadata"),
                ("Revision", "3", "i4", "42"),
            ] {
                let prop = one(
                    base.children().filter(|n| {
                        n.has_tag_name((CUSTOM, "property")) && attr(*n, "name") == Some(name)
                    }),
                    name,
                );
                assert_eq!(attr(prop, "pid"), Some(pid));
                assert_eq!(child(prop, VTYPE, typ).text(), Some(value));
            }
            assert_eq!(
                base.children()
                    .filter(|n| n.has_tag_name((CUSTOM, "property"))
                        && attr(*n, "name") == Some("_sc_src_1"))
                    .count(),
                usize::from(present)
            );
            w = checked_load(&p);
            assert_eq!(w.sheet(0).value(1, 1), Value::Number(amount));
            if present {
                confirm_sources(&w, "props");
            } else {
                assert!(w.sources.is_empty());
            }
        }
    }
}
