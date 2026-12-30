#![cfg(test)]
use super::*;

#[test]
fn m5p2d_sync_630_unrelated_source_edit_preserves_csv_binding() {
    use crate::external::{CsvOpts, Kind, Source};
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("member.csv");
    let shared = dir.path().join("host.csv");
    std::fs::write(&local, b"Value\r\n230\r\n").unwrap();
    std::fs::write(&shared, b"Value\r\n990\r\n").unwrap();
    let amount = |book: &Workbook| {
        let mut probe = book.clone();
        let source = probe.sources[0].clone();
        crate::external::refresh(&mut probe, 0, &source).unwrap();
        probe.sheet(0).value(1, 0)
    };
    let src1 = Source {
        name: "csv_sales".into(),
        kind: Kind::Csv {
            path: shared.to_string_lossy().into_owned(),
            delim: ',',
            header: true,
        },
        at: (0, 0),
        target_sheet: Some("Sheet1".into()),
        rows: 10,
        cols: 3,
        csv_opts: Some(CsvOpts::default()),
    };
    let mut host = Workbook::new_blank();
    let mut guest = Workbook::new_blank();
    let mut mine = src1.clone();
    if let Kind::Csv { path, .. } = &mut mine.kind {
        *path = local.to_string_lossy().into_owned();
    }
    host.sources = vec![src1.clone()];
    guest.sources = vec![mine.clone()];
    host.sheets[0].name = "Sheet1".into();
    guest.sheets[0].name = "Sheet1".into();
    assert_eq!(amount(&host), crate::Value::Number(990.));
    assert_eq!(amount(&guest), crate::Value::Number(230.));
    let update = Source {
        name: "Other".into(),
        kind: Kind::Internal {
            sheet: "Sheet1".into(),
            rect: (0, 0, 1, 1),
        },
        target_sheet: Some("Sheet1".into()),
        at: (20, 0),
        rows: 2,
        cols: 2,
        csv_opts: None,
    };
    let request = SheetMetaKind::ExternalSources {
        before: host.sources.clone(),
        after: vec![src1.clone(), update.clone()],
    };
    let accepted = guest.sheet_meta_admission(0, &request);
    assert_eq!(guest.apply_remote_peer_eq_meta(0, &request), (true, false));
    assert_eq!(amount(&guest), crate::Value::Number(230.));
    assert_eq!(guest.sources, vec![mine.clone(), update.clone()]);
    assert!(accepted.is_ok());
    assert!(host.apply_local_sheet_meta(0, &request).is_some());
    let correction = host.capture_meta_correction(0, &request).unwrap();
    assert_eq!(guest.apply_remote_peer_eq_meta(0, &correction), (false, false));
    assert_eq!(guest.sources, vec![mine.clone(), update.clone()]);
    assert_eq!(amount(&guest), crate::Value::Number(230.));
    let mut stale = host.sources.clone();
    stale[0].rows += 1;
    assert!(
        guest
            .sheet_meta_admission(
                0,
                &SheetMetaKind::ExternalSources {
                    before: stale,
                    after: vec![]
                }
            )
            .is_err()
    );
    let mut other = guest.sources.clone();
    if let Kind::Csv { path, .. } = &mut other[0].kind {
        *path = "intentional-rebind.csv".into();
    }
    let change = SheetMetaKind::ExternalSources {
        before: guest.sources.clone(),
        after: other.clone(),
    };
    assert!(guest.apply_local_sheet_meta(0, &change).is_some());
    assert_eq!(guest.sources, other);
}
