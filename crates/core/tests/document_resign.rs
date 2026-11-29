#![cfg(windows)]
use sheetcore::{Cell, Value, Workbook, document_sign, xlsx};
use std::path::Path;

#[test]
fn orphaned_content_type_default_does_not_make_an_unsigned_workbook_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plain.xlsx");
    xlsx::save_atomic(&path, &Workbook::new_blank()).unwrap();
    let types = String::from_utf8(xlsx::read_part(&path, "[Content_Types].xml").unwrap()).unwrap();
    let types=types.replace("</Types>",r#"<Default Extension="psdsor" ContentType="application/vnd.openxmlformats-package.digital-signature-origin"/></Types>"#);
    sheetcore::patch::append_entry(&path, "[Content_Types].xml", types.as_bytes()).unwrap();
    assert!(!document_sign::is_signed(&path).unwrap());
    sheetcore::patch::append_entry(&path, "custom/active.psdsor", b"").unwrap();
    assert!(document_sign::is_signed(&path).unwrap());
}

#[test]
fn a_vba_project_signature_is_not_a_document_signature() {
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/real_macro.xlsm");
    assert!(!document_sign::is_signed(&file).unwrap());
    let err = document_sign::resign_snapshot(Workbook::new_blank(), "not-a-fingerprint")
        .err()
        .unwrap();
    assert!(format!("{err:#}").contains("证书"));
}

#[test]
#[ignore = "requires isolated signed XLS/XLSB/OOXML fixture and an explicitly supplied disposable personal certificate"]
fn resign_existing_workbook_with_another_certificate() {
    sheetcore::office_compat::enable();
    let source = std::path::PathBuf::from(std::env::var_os("CELLAN_SIGN_QA_SOURCE").unwrap());
    let thumbprint = std::env::var("CELLAN_SIGN_QA_THUMBPRINT").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join(source.file_name().unwrap());
    if let Some(pw) = std::env::var_os("CELLAN_SIGN_QA_WRAP_PASSWORD") {
        sheetcore::crypto::encrypt(
            &target,
            &std::fs::read(&source).unwrap(),
            &sheetcore::crypto::EncryptionSettings {
                password: pw.into_string().unwrap(),
                spin: 1000,
            },
        )
        .unwrap();
    } else {
        std::fs::copy(&source, &target).unwrap();
    }
    let alternate = std::ffi::OsString::from(format!("{}:CELLAN-signature-test", target.display()));
    let supports_streams = std::fs::write(&alternate, b"source archive marker").is_ok();
    let mut book = if let Ok(password) = std::env::var("CELLAN_SIGN_QA_PASSWORD") {
        xlsx::load_with_password(&target, &password).unwrap()
    } else {
        xlsx::load(&target).unwrap()
    };
    assert!(book.document_signature_source.is_some());
    let amount = book.sheet(0).value(0, 0);
    let changed = match &amount {
        Value::Number(n) => Value::Number(n + 42.),
        Value::Text(_) => Value::Text("Confirmed".into()),
        Value::Bool(b) => Value::Bool(!b),
        _ => Value::Number(42.),
    };
    book.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: changed.clone(),
            formula: None,
        },
    );
    let use_wps_results = std::env::var_os("CELLAN_SIGN_QA_WPS_RESULTS").is_some();
    if use_wps_results {
        book.sheet_mut(0).set(
            4,
            4,
            Cell {
                value: Value::Number(0.0),
                formula: Some("=RAND()".into()),
            },
        );
    }
    let original = std::fs::read(&target).unwrap();
    assert!(xlsx::save_atomic(&target, &book).is_err());
    // An external editor can finish saving while the certificate chooser is open.
    {
        use std::io::Write;
        std::fs::OpenOptions::new()
            .append(true)
            .open(&target)
            .unwrap()
            .write_all(b"other writer")
            .unwrap();
        let conflict = std::fs::read(&target).unwrap();
        assert!(document_sign::resign_snapshot(book.clone(), &thumbprint).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), conflict);
        std::fs::write(&target, &original).unwrap();
    }
    assert!(document_sign::resign_snapshot(book.clone(), &"0".repeat(40)).is_err());
    assert_eq!(std::fs::read(&target).unwrap(), original);
    if use_wps_results {
        let error = document_sign::resign_snapshot(book.clone(), &thumbprint)
            .err()
            .unwrap();
        assert!(
            format!("{error:#}").contains("仅按 WPS 当前结果签署"),
            "{error:#}"
        );
        assert_eq!(std::fs::read(&target).unwrap(), original);
    }
    let (receipt, _) =
        document_sign::resign_snapshot_with_wps_mode(book.clone(), &thumbprint, use_wps_results)
            .unwrap();
    receipt.apply_to(&mut book);
    assert!(book.document_signature_source.is_some());
    assert_ne!(std::fs::read(&target).unwrap(), original);
    let reopened = if let Ok(password) = std::env::var("CELLAN_SIGN_QA_PASSWORD") {
        assert!(sheetcore::crypto::needs_password(&target));
        xlsx::load_with_password(&target, &password).unwrap()
    } else {
        xlsx::load(&target).unwrap()
    };
    assert_eq!(
        book.document_signature_source,
        reopened.document_signature_source
    );
    assert_eq!(reopened.sheet(0).value(0, 0), changed);
    if supports_streams {
        assert_eq!(std::fs::read(&alternate).unwrap(), b"source archive marker");
    }
    if let Some(path) = std::env::var_os("CELLAN_SIGN_QA_RESULT") {
        std::fs::copy(&target, path).unwrap();
    }
}
