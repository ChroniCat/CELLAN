use super::*;
use crate::model::{Cell, Sheet, Value, Workbook};
use std::io::Write;

fn sample_workbook_with_date_and_formula() -> Workbook {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "总账".to_owned();
    wb.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Text("日期".into()),
            formula: None,
        },
    );
    wb.sheets[0].set(
        0,
        1,
        Cell {
            value: Value::Text("金额".into()),
            formula: None,
        },
    );
    wb.sheets[0].set(
        1,
        0,
        Cell {
            value: Value::Number(45658.0), // 2025-01-01
            formula: None,
        },
    );
    let mut date_style = crate::style::CellStyle::default();
    date_style.format = "yyyy-mm-dd".to_owned();
    let date_sid = wb.styles.intern(date_style);
    wb.sheets[0].set_style(1, 0, date_sid);

    wb.sheets[0].set(
        1,
        1,
        Cell {
            value: Value::Number(1234.5),
            formula: None,
        },
    );
    wb.sheets[0].set(
        2,
        1,
        Cell {
            value: Value::Number(2469.0),
            formula: Some("=B2*2".into()),
        },
    );

    let mut s2 = Sheet::new("明细");
    s2.set(
        0,
        0,
        Cell {
            value: Value::Text("项目A".into()),
            formula: None,
        },
    );
    wb.sheets.push(s2);
    wb
}

/// Inject a synthetic incompressible binary media part (pseudo-random PNG payload)
/// into an existing `.xlsx` archive so media dedup is realistically exercised.
fn inject_media_part(xlsx_path: &Path, media_name: &str, payload: &[u8]) {
    let original = fs::read(xlsx_path).unwrap();
    let mut src = ZipArchive::new(io::Cursor::new(original)).unwrap();
    let mut out = Vec::new();
    {
        let mut zw = ZipWriter::new(io::Cursor::new(&mut out));
        for i in 0..src.len() {
            let entry = src.by_index_raw(i).unwrap();
            zw.raw_copy_file(entry).unwrap();
        }
        zw.start_file(
            media_name,
            SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
        )
        .unwrap();
        zw.write_all(payload).unwrap();
        zw.finish().unwrap();
    }
    fs::write(xlsx_path, out).unwrap();
}

fn pseudo_random_bytes(len: usize, seed: u64) -> Vec<u8> {
    let mut s = seed;
    let mut out = vec![0u8; len];
    for b in &mut out {
        s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        *b = (s >> 33) as u8;
    }
    out
}

#[test]
fn multi_sheet_and_media_xlsx_incremental_dedup_and_roundtrip() {
    let tmp = tempfile::tempdir().unwrap();
    let vault = Vault::open(tmp.path().join("vault")).unwrap();
    let book_path = tmp.path().join("finance.xlsx");

    let mut wb = sample_workbook_with_date_and_formula();
    crate::xlsx::save_atomic(&book_path, &wb).unwrap();
    let media = pseudo_random_bytes(512 * 1024, 0xA1B2_C3D4);
    inject_media_part(&book_path, "xl/media/image1.png", &media);

    // Reload so the workbook tracks the package with media.
    wb = crate::xlsx::load(&book_path).unwrap();

    let first = vault
        .capture_file(CaptureFileRequest {
            source_path: book_path.clone(),
            doc_key: DocKey::Path(normalize_doc_path(&book_path)),
            title: "finance.xlsx".into(),
            original_path: Some(book_path.clone()),
            ext: Some("xlsx".into()),
            trigger: BackupTrigger::PostSave,
            note: "初始版本".into(),
            is_unsigned_draft: false,
            load_incomplete: false,
            sheet_names: Vec::new(),
        })
        .unwrap();
    let m1 = match first {
        CaptureOutcome::Created(m) => m,
        CaptureOutcome::Unchanged(_) => panic!("first capture must create snapshot"),
    };
    assert_eq!(m1.sheet_count, 2);
    assert_eq!(m1.sheet_names, vec!["总账", "明细"]);
    assert!(m1.added_bytes > 400 * 1024, "first capture stores media bytes");

    // Edit one cell and save again (delta save preserves xl/media/image1.png verbatim).
    wb.sheets[0].set(
        1,
        1,
        Cell {
            value: Value::Number(9999.0),
            formula: None,
        },
    );
    crate::xlsx::save_atomic(&book_path, &wb).unwrap();

    let second = vault
        .capture_file(CaptureFileRequest {
            source_path: book_path.clone(),
            doc_key: DocKey::Path(normalize_doc_path(&book_path)),
            title: "finance.xlsx".into(),
            original_path: Some(book_path.clone()),
            ext: Some("xlsx".into()),
            trigger: BackupTrigger::PostSave,
            note: "修改金额".into(),
            is_unsigned_draft: false,
            load_incomplete: false,
            sheet_names: Vec::new(),
        })
        .unwrap();
    let m2 = match second {
        CaptureOutcome::Created(m) => m,
        CaptureOutcome::Unchanged(_) => panic!("edited file must create second snapshot"),
    };
    assert!(
        m2.added_bytes < m2.logical_bytes / 10,
        "incremental backup must dedup unchanged media & parts: added={} logical={}",
        m2.added_bytes,
        m2.logical_bytes
    );
    assert!(m2.reused_bytes >= 512 * 1024);

    // Preview formats date using `format_cell_display`, NOT raw serial "45658".
    let preview = vault
        .preview_snapshot(&m1.doc_id, &m1.snap_id, None, 6, 5)
        .unwrap();
    assert_eq!(preview.sheets.len(), 2);
    assert_eq!(preview.sheets[0].name, "总账");
    assert_eq!(preview.sheets[0].rows[1][0], "2025-01-01");
    assert_eq!(preview.sheets[0].rows[1][1], "1234.5");

    // Export snapshot 1 to a new file and verify media + cell values roundtrip faithfully.
    let exported = tmp.path().join("restored_v1.xlsx");
    vault.export_snapshot(&m1.doc_id, &m1.snap_id, &exported).unwrap();
    // Export must refuse overwriting existing file.
    assert!(vault.export_snapshot(&m1.doc_id, &m1.snap_id, &exported).is_err());

    let restored_wb = crate::xlsx::load(&exported).unwrap();
    assert_eq!(
        restored_wb.sheets[0].get(1, 1).map(|c| c.value.clone()),
        Some(Value::Number(1234.5))
    );
    assert_eq!(restored_wb.sheets[0].formula_of(2, 1), Some("=B2*2"));
    let restored_media = crate::xlsx::read_part(&exported, "xl/media/image1.png").unwrap();
    assert_eq!(restored_media, media);
}

#[test]
fn large_single_sheet_fastcdc_dedup_on_small_edit() {
    let tmp = tempfile::tempdir().unwrap();
    let vault = Vault::open(tmp.path().join("vault")).unwrap();
    let book_path = tmp.path().join("big_sheet.xlsx");

    let mut wb = Workbook::new_blank();
    for r in 0..10_000u32 {
        wb.sheets[0].set(
            r,
            0,
            Cell {
                value: Value::Text(format!("ROW-{r:05}-PAYLOAD-DATA").into()),
                formula: None,
            },
        );
        wb.sheets[0].set(
            r,
            1,
            Cell {
                value: Value::Number((r as f64) * 1.25 + 100.0),
                formula: None,
            },
        );
        wb.sheets[0].set(
            r,
            2,
            Cell {
                value: Value::Number((r as f64) * 3.5),
                formula: None,
            },
        );
    }
    crate::xlsx::save_atomic(&book_path, &wb).unwrap();
    wb = crate::xlsx::load(&book_path).unwrap();

    let c1 = vault
        .capture_file(CaptureFileRequest {
            source_path: book_path.clone(),
            doc_key: DocKey::Path(normalize_doc_path(&book_path)),
            title: "big_sheet.xlsx".into(),
            original_path: Some(book_path.clone()),
            ext: Some("xlsx".into()),
            trigger: BackupTrigger::TimedIncremental,
            note: String::new(),
            is_unsigned_draft: false,
            load_incomplete: false,
            sheet_names: Vec::new(),
        })
        .unwrap();
    let m1 = c1.meta().clone();

    // Edit just 1 cell in the middle of the 10,000-row worksheet.
    wb.sheets[0].set(
        5_000,
        1,
        Cell {
            value: Value::Number(777_777.0),
            formula: None,
        },
    );
    crate::xlsx::save_atomic(&book_path, &wb).unwrap();

    let c2 = vault
        .capture_file(CaptureFileRequest {
            source_path: book_path.clone(),
            doc_key: DocKey::Path(normalize_doc_path(&book_path)),
            title: "big_sheet.xlsx".into(),
            original_path: Some(book_path.clone()),
            ext: Some("xlsx".into()),
            trigger: BackupTrigger::TimedIncremental,
            note: String::new(),
            is_unsigned_draft: false,
            load_incomplete: false,
            sheet_names: Vec::new(),
        })
        .unwrap();
    let m2 = match c2 {
        CaptureOutcome::Created(m) => m,
        CaptureOutcome::Unchanged(_) => panic!("edited big sheet must create new snapshot"),
    };

    // Most FastCDC chunks of the ~1 MB uncompressed sheet1.xml must be reused.
    let ratio = m2.added_bytes as f64 / (m1.added_bytes.max(1) as f64);
    assert!(
        ratio < 0.35 && m2.reused_bytes > 500 * 1024,
        "FastCDC should reuse the majority of a 10k-row sheet on 1-cell edit: m1.added={} m2.added={} m2.reused={} ratio={ratio:.2}",
        m1.added_bytes,
        m2.added_bytes,
        m2.reused_bytes
    );

    // Materialize v2 and confirm the edit is exact.
    let mat = vault.materialize_to_temp(&m2.doc_id, &m2.snap_id).unwrap();
    let loaded = crate::xlsx::load(mat.path()).unwrap();
    assert_eq!(loaded.sheets[0].get_f64(5_000, 1), Some(777_777.0));
    assert_eq!(loaded.sheets[0].get_f64(9_999, 1), Some(9999.0 * 1.25 + 100.0));
}

fn save_request(path: &Path, trigger: BackupTrigger) -> CaptureFileRequest {
    CaptureFileRequest {
        source_path: path.to_owned(),
        doc_key: DocKey::Path(normalize_doc_path(path)),
        title: "save".into(),
        original_path: Some(path.to_owned()),
        ext: None,
        trigger,
        note: String::new(),
        is_unsigned_draft: false,
        load_incomplete: false,
        sheet_names: Vec::new(),
    }
}

fn measured_capture(
    vault: &Vault,
    request: CaptureFileRequest,
    expected: Option<[u8; 32]>,
) -> (CaptureOutcome, u64) {
    measured_capture_mode(vault, request, expected, false)
}

fn measured_capture_mode(
    vault: &Vault,
    request: CaptureFileRequest,
    expected: Option<[u8; 32]>,
    large_autosave: bool,
) -> (CaptureOutcome, u64) {
    struct Counted<'a>(File, &'a std::cell::Cell<u64>);
    impl Read for Counted<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.0.read(buf)?;
            self.1.set(self.1.get() + n as u64);
            Ok(n)
        }
    }
    impl Seek for Counted<'_> {
        fn seek(&mut self, pos: io::SeekFrom) -> io::Result<u64> {
            self.0.seek(pos)
        }
    }
    let bytes = std::cell::Cell::new(0);
    let outcome = vault
        .capture_with_source(request, expected, large_autosave, |path| {
            let (file, len) = open_capture_source(path)?;
            Ok((Counted(file, &bytes), len))
        })
        .unwrap();
    (outcome, bytes.get())
}

#[test]
fn presave_reuses_only_latest_approved_path_without_reading_source() {
    let tmp = tempfile::tempdir().unwrap();
    let vault = Vault::open(tmp.path().join("vault")).unwrap();
    let path = tmp.path().join("original.bin");
    let original = b"approved";
    let digest: [u8; 32] = Sha256::digest(original).into();
    fs::write(&path, original).unwrap();
    let first = vault
        .capture_file(save_request(&path, BackupTrigger::PostSave))
        .unwrap();
    let req = || save_request(&path, BackupTrigger::PreSave);
    let mut normalized = req();
    normalized.doc_key = DocKey::Path(path.to_string_lossy().into_owned());
    let (hit, read) = measured_capture(&vault, normalized, Some(digest));
    assert_eq!(read, 0);
    assert_eq!(hit.meta(), first.meta());
    assert!(!hit.is_created());
    for expected in [None, Some([0; 32])] {
        let (_, read) = measured_capture(&vault, req(), expected);
        assert_eq!(read, original.len() as u64);
    }

    // Same length and document key but a different source (e.g. a staged file).
    let mut staged = req();
    staged.source_path = tmp.path().join("different.bin");
    fs::write(&staged.source_path, b"modified").unwrap();
    let (other, read) = measured_capture(&vault, staged, Some(digest));
    assert_eq!(read, 2 * original.len() as u64);
    assert!(other.is_created());
    // The earlier snapshot still exists, but is no longer the latest.
    let (restored, read) = measured_capture(&vault, req(), Some(digest));
    assert!(restored.is_created());
    assert_eq!(read, 2 * original.len() as u64);
    let manual = save_request(&path, BackupTrigger::Manual);
    let explicit = vault.capture_before_save(manual, Some(digest)).unwrap();
    assert!(explicit.is_created());
}

#[test]
fn presave_repairs_missing_objects_and_rejects_corruption() {
    let tmp = tempfile::tempdir().unwrap();
    let vault = Vault::open(tmp.path().join("vault")).unwrap();
    let path = tmp.path().join("original.xlsx");
    crate::xlsx::save_atomic(&path, &sample_workbook_with_date_and_formula()).unwrap();
    let digest = Some(Sha256::digest(fs::read(&path).unwrap()).into());
    let req = || save_request(&path, BackupTrigger::PreSave);
    let first = vault.capture_before_save(req(), digest).unwrap();
    let meta = first.meta();
    let manifest = read_manifest(&vault.snap_path(&meta.doc_id, &meta.snap_id).unwrap()).unwrap();
    let id = manifest.payload.unique_chunks().into_iter().next().unwrap();
    let object = vault.object_path(&id).unwrap();
    fs::remove_file(&object).unwrap();
    let (repaired, read) = measured_capture(&vault, req(), digest);
    assert!(read >= meta.logical_bytes);
    let verified = vault.verify_snapshot(&meta.doc_id, &meta.snap_id).unwrap();
    assert!(verified.ok);
    let mut sealed = fs::read(&object).unwrap();
    sealed[0] ^= 1;
    fs::write(&object, sealed).unwrap();
    vault
        .set_pinned(&meta.doc_id, &repaired.meta().snap_id, true)
        .unwrap();
    let another = manifest
        .payload
        .unique_chunks()
        .into_iter()
        .find(|other| other != &id)
        .unwrap();
    fs::remove_file(vault.object_path(&another).unwrap()).unwrap();
    assert!(matches!(
        vault.capture_before_save(req(), digest),
        Err(VaultError::CorruptedChunk { .. })
    ));
}

#[test]
fn postsave_reads_small_ooxml_once_and_streams_over_limit() {
    let tmp = tempfile::tempdir().unwrap();
    let vault = Vault::open(tmp.path().join("vault")).unwrap();
    let path = tmp.path().join("saved.xlsx");
    crate::xlsx::save_atomic(&path, &sample_workbook_with_date_and_formula()).unwrap();
    let post = |path| save_request(path, BackupTrigger::PostSave);
    let (saved, read) = measured_capture(&vault, post(&path), None);
    let meta = saved.meta();
    assert_eq!(read, fs::metadata(&path).unwrap().len());
    assert_eq!(meta.sheet_names[0], "总账");
    let verified = vault.verify_snapshot(&meta.doc_id, &meta.snap_id).unwrap();
    assert!(verified.ok);

    let large = tmp.path().join("large.bin");
    File::create(&large)
        .unwrap()
        .set_len(CAPTURE_BUFFER_LIMIT + 1)
        .unwrap();
    let (saved, read) = measured_capture(&vault, post(&large), None);
    assert_eq!(saved.meta().logical_bytes, CAPTURE_BUFFER_LIMIT + 1);
    assert_eq!(read, 2 * (CAPTURE_BUFFER_LIMIT + 1));
}

// Keep the fixture cheap to build and valid to reopen. Padding after the XML
// root gives the worksheet the same expansion ratio as repetitive rows.
fn compressible_worksheet(path: &Path) {
    crate::xlsx::save_atomic(path, &sample_workbook_with_date_and_formula()).unwrap();
    let mut zip = ZipArchive::new(io::Cursor::new(fs::read(path).unwrap())).unwrap();
    let mut out = ZipWriter::new(io::Cursor::new(Vec::new()));
    for i in 0..zip.len() {
        let raw = zip.by_index_raw(i).unwrap();
        if raw.name().unwrap().as_ref() != "xl/worksheets/sheet1.xml" {
            out.raw_copy_file(raw).unwrap();
            continue;
        }
        drop(raw);
        let mut part = zip.by_index(i).unwrap();
        let part_name = part.name().unwrap().into_owned();
        out.start_file(
            part_name,
            SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
        )
        .unwrap();
        io::copy(&mut part, &mut out).unwrap();
        out.write_all(&vec![b' '; LARGE_WORKSHEET_BYTES as usize])
            .unwrap();
    }
    fs::write(path, out.finish().unwrap().into_inner()).unwrap();
}

fn saved_payload(vault: &Vault, snapshot: &CaptureOutcome) -> SnapshotPayload {
    let meta = snapshot.meta();
    read_manifest(&vault.snap_path(&meta.doc_id, &meta.snap_id).unwrap())
        .unwrap()
        .payload
}

#[test]
fn large_autosave_preserves_first_package_then_resumes_part_dedup() {
    let tmp = tempfile::tempdir().unwrap();
    let vault = Vault::open(tmp.path().join("vault")).unwrap();
    let path = tmp.path().join("large.xlsx");
    compressible_worksheet(&path);
    let original = fs::read(&path).unwrap();
    let expected = Some(Sha256::digest(&original).into());
    let before = || save_request(&path, BackupTrigger::PreSave);
    let (first, read) = measured_capture_mode(&vault, before(), expected, true);
    assert_eq!(read, original.len() as u64);
    let meta = first.meta();
    assert_eq!(meta.sheet_names, ["总账", "明细"]);
    assert!(matches!(
        saved_payload(&vault, &first),
        SnapshotPayload::RawChunks { .. }
    ));
    let copy = vault
        .materialize_to_temp(&meta.doc_id, &meta.snap_id)
        .unwrap();
    assert_eq!(fs::read(copy.path()).unwrap(), original);
    assert_eq!(crate::xlsx::load(copy.path()).unwrap().sheets.len(), 2);
    let hit = vault
        .capture_before_large_autosave(before(), expected)
        .unwrap();
    assert_eq!(hit.meta().snap_id, meta.snap_id);

    let post = || {
        vault
            .capture_file(save_request(&path, BackupTrigger::PostSave))
            .unwrap()
    };
    inject_media_part(&path, "xl/media/one.png", b"one");
    let next = post();
    assert!(matches!(
        saved_payload(&vault, &next),
        SnapshotPayload::OoxmlParts { .. }
    ));
    inject_media_part(&path, "xl/media/two.png", b"two");
    let edited = post();
    assert!(edited.is_created());
    assert!(edited.meta().reused_bytes >= LARGE_WORKSHEET_BYTES);
    assert!(!post().is_created());
}

#[test]
fn large_autosave_first_capture_checks_crc_and_preserves_regular_captures() {
    let tmp = tempfile::tempdir().unwrap();
    let vault = Vault::open(tmp.path().join("vault")).unwrap();
    let path = tmp.path().join("original.xlsx");
    compressible_worksheet(&path);
    let req = || save_request(&path, BackupTrigger::PreSave);
    let bytes = fs::read(&path).unwrap();
    let marker = b"stored-crc-test-marker";
    inject_media_part(&path, "xl/media/marker.png", marker);
    let mut damaged = fs::read(&path).unwrap();
    let offset = damaged
        .windows(marker.len())
        .position(|s| s == marker)
        .unwrap();
    damaged[offset] ^= 1;
    fs::write(&path, damaged).unwrap();
    assert!(vault.capture_before_large_autosave(req(), None).is_err());
    assert!(
        vault
            .list_snapshots(&doc_id_for_path(&path))
            .unwrap()
            .is_empty()
    );

    fs::write(&path, bytes).unwrap();
    let regular = vault.capture_before_save(req(), None).unwrap();
    assert!(matches!(
        saved_payload(&vault, &regular),
        SnapshotPayload::OoxmlParts { .. }
    ));
    inject_media_part(&path, "xl/media/marker.png", marker);
    let later = vault.capture_before_large_autosave(req(), None).unwrap();
    assert!(matches!(
        saved_payload(&vault, &later),
        SnapshotPayload::OoxmlParts { .. }
    ));
    assert!(later.meta().reused_bytes >= LARGE_WORKSHEET_BYTES);
}

#[test]
fn auto_skip_identical_vs_manual_and_prerestore_zero_added_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    let vault = Vault::open(tmp.path().join("vault")).unwrap();
    let book_path = tmp.path().join("notes.xlsx");

    let wb = sample_workbook_with_date_and_formula();
    crate::xlsx::save_atomic(&book_path, &wb).unwrap();

    let req = |trigger, note: &str| CaptureFileRequest {
        source_path: book_path.clone(),
        doc_key: DocKey::Path(normalize_doc_path(&book_path)),
        title: "notes.xlsx".into(),
        original_path: Some(book_path.clone()),
        ext: Some("xlsx".into()),
        trigger,
        note: note.into(),
        is_unsigned_draft: false,
        load_incomplete: false,
        sheet_names: Vec::new(),
    };

    let c1 = vault.capture_file(req(BackupTrigger::TimedIncremental, "")).unwrap();
    assert!(c1.is_created());

    // Identical automatic trigger skips duplicate creation.
    let c2 = vault.capture_file(req(BackupTrigger::TimedIncremental, "")).unwrap();
    assert!(!c2.is_created());
    assert_eq!(c2.meta().snap_id, c1.meta().snap_id);

    // Manual checkpoint always records with 0 added bytes and preserves note.
    let c3 = vault
        .capture_file(req(BackupTrigger::Manual, "月结归档节点"))
        .unwrap();
    assert!(c3.is_created());
    assert_eq!(c3.meta().added_bytes, 0);
    assert_eq!(c3.meta().note, "月结归档节点");

    // PreRestore safety checkpoint also always records with 0 added bytes.
    let c4 = vault
        .capture_file(req(BackupTrigger::PreRestore, "恢复前保护"))
        .unwrap();
    assert!(c4.is_created());
    assert_eq!(c4.meta().added_bytes, 0);

    let snaps = vault.list_snapshots(&c1.meta().doc_id).unwrap();
    assert_eq!(snaps.len(), 3);
}

#[test]
fn password_encrypted_and_binary_raw_chunks_exact_roundtrip() {
    let tmp = tempfile::tempdir().unwrap();
    let vault = Vault::open(tmp.path().join("vault")).unwrap();

    // 1. Password-protected OOXML workbook -> stored byte-exact via RawChunks.
    let enc_path = tmp.path().join("secret.xlsx");
    let mut wb = sample_workbook_with_date_and_formula();
    wb.encryption = Some(crate::crypto::EncryptionSettings {
        password: "cellan-pass-2026".into(),
        spin: 1_000, // fast spin for unit tests
    });
    crate::xlsx::save_atomic(&enc_path, &wb).unwrap();
    let original_enc_bytes = fs::read(&enc_path).unwrap();

    let cap = vault
        .capture_file(CaptureFileRequest {
            source_path: enc_path.clone(),
            doc_key: DocKey::Path(normalize_doc_path(&enc_path)),
            title: "secret.xlsx".into(),
            original_path: Some(enc_path.clone()),
            ext: Some("xlsx".into()),
            trigger: BackupTrigger::PostSave,
            note: String::new(),
            is_unsigned_draft: false,
            load_incomplete: false,
            sheet_names: Vec::new(),
        })
        .unwrap();
    let meta = cap.meta().clone();
    assert!(meta.is_encrypted);

    // Preview without password -> NeedsPassword.
    assert!(matches!(
        vault.preview_snapshot(&meta.doc_id, &meta.snap_id, None, 6, 5),
        Err(VaultError::NeedsPassword)
    ));
    // Preview with wrong password -> WrongPassword.
    assert!(matches!(
        vault.preview_snapshot(&meta.doc_id, &meta.snap_id, Some("wrong"), 6, 5),
        Err(VaultError::WrongPassword)
    ));
    // Preview with correct password -> succeeds with formatted date.
    let preview = vault
        .preview_snapshot(&meta.doc_id, &meta.snap_id, Some("cellan-pass-2026"), 6, 5)
        .unwrap();
    assert_eq!(preview.sheets[0].rows[1][0], "2025-01-01");

    // Exported copy must be 100% byte-for-byte identical to the encrypted CFB file.
    let exported_enc = tmp.path().join("secret_copy.xlsx");
    vault
        .export_snapshot(&meta.doc_id, &meta.snap_id, &exported_enc)
        .unwrap();
    assert_eq!(fs::read(&exported_enc).unwrap(), original_enc_bytes);

    // 2. Binary `.xls`-style payload -> RawChunks byte-exact + FastCDC dedup on small patch.
    let bin_path = tmp.path().join("legacy.xls");
    let mut bin_data = pseudo_random_bytes(320 * 1024, 0x55AA_1234);
    fs::write(&bin_path, &bin_data).unwrap();
    let b1 = vault
        .capture_file(CaptureFileRequest {
            source_path: bin_path.clone(),
            doc_key: DocKey::Path(normalize_doc_path(&bin_path)),
            title: "legacy.xls".into(),
            original_path: Some(bin_path.clone()),
            ext: Some("xls".into()),
            trigger: BackupTrigger::PostSave,
            note: String::new(),
            is_unsigned_draft: false,
            load_incomplete: false,
            sheet_names: Vec::new(),
        })
        .unwrap()
        .meta()
        .clone();

    // Flip a few bytes near the start; later FastCDC chunks should dedup.
    bin_data[128..136].copy_from_slice(b"PATCHED!");
    fs::write(&bin_path, &bin_data).unwrap();
    let b2 = vault
        .capture_file(CaptureFileRequest {
            source_path: bin_path.clone(),
            doc_key: DocKey::Path(normalize_doc_path(&bin_path)),
            title: "legacy.xls".into(),
            original_path: Some(bin_path.clone()),
            ext: Some("xls".into()),
            trigger: BackupTrigger::PostSave,
            note: String::new(),
            is_unsigned_draft: false,
            load_incomplete: false,
            sheet_names: Vec::new(),
        })
        .unwrap()
        .meta()
        .clone();
    assert!(
        b2.added_bytes < b1.added_bytes / 2,
        "binary RawChunks should dedup untouched regions: b1={} b2={}",
        b1.added_bytes,
        b2.added_bytes
    );

    let mat_bin = vault.materialize_to_temp(&b2.doc_id, &b2.snap_id).unwrap();
    assert_eq!(fs::read(mat_bin.path()).unwrap(), bin_data);
}

#[test]
fn untitled_workbook_capture_fingerprint_and_rekey_migration() {
    let tmp = tempfile::tempdir().unwrap();
    let vault = Vault::open(tmp.path().join("vault")).unwrap();

    let mut wb = Workbook::new_blank();
    let fp1 = workbook_fingerprint(&wb);
    assert_eq!(fp1, workbook_fingerprint(&wb));

    wb.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Text("草稿1".into()),
            formula: None,
        },
    );
    let fp2 = workbook_fingerprint(&wb);
    assert_ne!(fp1, fp2, "cell edit must change workbook_fingerprint");
    // Two different write-reservation policies in a row leave the same dirty flag behind.
    wb.file_sharing_dirty = true;
    wb.file_sharing = Some(crate::file_sharing::FileSharing::new(true, "甲".into(), None));
    let fp_policy = workbook_fingerprint(&wb);
    wb.file_sharing = Some(crate::file_sharing::FileSharing::new(false, "乙".into(), None));
    assert_ne!(fp_policy, workbook_fingerprint(&wb));
    wb.file_sharing = None;
    wb.file_sharing_dirty = false;
    assert_eq!(fp2, workbook_fingerprint(&wb));

    let uid = "untitled-session-42";
    let c1 = vault
        .capture_workbook(
            &wb,
            CaptureWorkbookRequest {
                doc_key: DocKey::Untitled(uid.into()),
                title: "工作簿1".into(),
                original_path: None,
                ext: None,
                trigger: BackupTrigger::TimedIncremental,
                note: String::new(),
            },
        )
        .unwrap();
    assert!(c1.is_created());

    // Capturing the exact same in-memory workbook again automatically skips duplicate (content_hash).
    let c_dup = vault
        .capture_workbook(
            &wb,
            CaptureWorkbookRequest {
                doc_key: DocKey::Untitled(uid.into()),
                title: "工作簿1".into(),
                original_path: None,
                ext: None,
                trigger: BackupTrigger::TimedIncremental,
                note: String::new(),
            },
        )
        .unwrap();
    assert!(!c_dup.is_created());

    // Edit again and capture second untitled snapshot.
    wb.sheets[0].set(
        0,
        1,
        Cell {
            value: Value::Number(42.0),
            formula: None,
        },
    );
    let c2 = vault
        .capture_workbook(
            &wb,
            CaptureWorkbookRequest {
                doc_key: DocKey::Untitled(uid.into()),
                title: "工作簿1".into(),
                original_path: None,
                ext: None,
                trigger: BackupTrigger::Manual,
                note: "保存前手工留档".into(),
            },
        )
        .unwrap();
    assert!(c2.is_created());

    let untitled_id = doc_id_for_untitled(uid);
    assert_eq!(vault.list_snapshots(&untitled_id).unwrap().len(), 2);

    // User saves untitled workbook to disk -> rekey migrates both snapshots seamlessly.
    let saved_path = tmp.path().join("正式报表.xlsx");
    let new_doc_id = vault
        .rekey_untitled(uid, &saved_path, "正式报表.xlsx")
        .unwrap()
        .expect("should migrate untitled snapshots");
    assert_eq!(new_doc_id, doc_id_for_path(&saved_path));
    assert!(vault.list_snapshots(&untitled_id).unwrap().is_empty());

    let migrated = vault.list_snapshots(&new_doc_id).unwrap();
    assert_eq!(migrated.len(), 2);
    assert!(migrated.iter().all(|m| m.title == "正式报表.xlsx"));
    assert!(migrated.iter().all(|m| m.original_path.is_some()));

    let docs = vault.list_docs().unwrap();
    assert_eq!(docs.len(), 1);
    assert_eq!(docs[0].doc_id, new_doc_id);
}

#[test]
fn pin_protection_retention_quota_and_mark_sweep_gc() {
    let tmp = tempfile::tempdir().unwrap();
    let vault = Vault::open(tmp.path().join("vault")).unwrap();
    let book = tmp.path().join("quota_test.bin");

    // Create 5 distinct 100 KiB snapshots (incompressible random data -> unique chunks each).
    let mut ids = Vec::new();
    for i in 0..5u64 {
        let data = pseudo_random_bytes(100 * 1024, 1000 + i);
        fs::write(&book, &data).unwrap();
        let m = vault
            .capture_file(CaptureFileRequest {
                source_path: book.clone(),
                doc_key: DocKey::Path(normalize_doc_path(&book)),
                title: "quota_test.bin".into(),
                original_path: Some(book.clone()),
                ext: Some("bin".into()),
                trigger: BackupTrigger::Manual,
                note: format!("v{i}"),
                is_unsigned_draft: false,
                load_incomplete: false,
                sheet_names: Vec::new(),
            })
            .unwrap()
            .meta()
            .clone();
        ids.push(m);
    }

    let doc_id = ids[0].doc_id.clone();
    // Pin the oldest snapshot (v0).
    let pinned = vault.set_pinned(&doc_id, &ids[0].snap_id, true).unwrap();
    assert!(pinned.pinned);

    // Deleting a pinned snapshot must be refused with SnapshotPinned.
    assert!(matches!(
        vault.delete_snapshot(&doc_id, &ids[0].snap_id),
        Err(VaultError::SnapshotPinned { .. })
    ));

    // Plant stale temp files to verify GC cleans them up.
    fs::write(vault.root().join(".catalog.json.tmp-stale"), b"junk").unwrap();
    fs::write(
        vault.root().join("snapshots").join(&doc_id).join(".snap.tmp-stale"),
        b"junk",
    )
    .unwrap();

    // Enforce max_versions_per_doc = 2 (unpinned): keeps v4, v3 + pinned v0; evicts v2, v1.
    let rep1 = vault
        .enforce_retention(&RetentionPolicy {
            max_versions_per_doc: 2,
            max_age_days: 0,
            max_total_bytes: 0,
        })
        .unwrap();
    assert_eq!(rep1.deleted_snapshots, 2);
    assert!(rep1.gc.removed_chunks >= 2);
    assert!(rep1.gc.freed_bytes > 180 * 1024);
    assert_eq!(rep1.gc.removed_temp_files, 2);
    assert!(!rep1.pinned_exceeds_quota);

    let remaining = vault.list_snapshots(&doc_id).unwrap();
    assert_eq!(remaining.len(), 3);
    assert!(remaining.iter().any(|s| s.snap_id == ids[0].snap_id && s.pinned));
    assert!(remaining.iter().any(|s| s.snap_id == ids[4].snap_id));
    assert!(remaining.iter().any(|s| s.snap_id == ids[3].snap_id));

    // Enforce tiny quota smaller than pinned v0 alone -> evicts v3 & v4, keeps pinned v0, sets warning!
    let rep2 = vault
        .enforce_retention(&RetentionPolicy {
            max_versions_per_doc: 50,
            max_age_days: 0,
            max_total_bytes: 16 * 1024,
        })
        .unwrap();
    assert_eq!(rep2.deleted_snapshots, 2);
    assert!(rep2.pinned_exceeds_quota);

    let after_quota = vault.list_snapshots(&doc_id).unwrap();
    assert_eq!(after_quota.len(), 1);
    assert_eq!(after_quota[0].snap_id, ids[0].snap_id);
    assert!(vault.verify_snapshot(&doc_id, &ids[0].snap_id).unwrap().ok);
    assert!(vault.stats().unwrap().pinned_exceeds_quota);

    // Unpinning allows deletion, followed by GC freeing all remaining chunks.
    vault.set_pinned(&doc_id, &ids[0].snap_id, false).unwrap();
    vault.delete_snapshot(&doc_id, &ids[0].snap_id).unwrap();
    let gc = vault.gc().unwrap();
    assert!(gc.removed_chunks >= 1);
    assert_eq!(gc.live_chunks, 0);
    assert_eq!(gc.live_bytes, 0);
}

#[test]
fn corruption_resilience_catalog_rebuild_tampered_chunk_and_unreadable_key() {
    let tmp = tempfile::tempdir().unwrap();
    let vault_root = tmp.path().join("vault");
    let vault = Vault::open(vault_root.clone()).unwrap();

    let f1 = tmp.path().join("doc.bin");
    fs::write(&f1, pseudo_random_bytes(80 * 1024, 1)).unwrap();
    let m1 = vault
        .capture_file(CaptureFileRequest {
            source_path: f1.clone(),
            doc_key: DocKey::Path(normalize_doc_path(&f1)),
            title: "doc.bin".into(),
            original_path: Some(f1.clone()),
            ext: Some("bin".into()),
            trigger: BackupTrigger::Manual,
            note: "snap1".into(),
            is_unsigned_draft: false,
            load_incomplete: false,
            sheet_names: Vec::new(),
        })
        .unwrap()
        .meta()
        .clone();

    fs::write(&f1, pseudo_random_bytes(80 * 1024, 2)).unwrap();
    let m2 = vault
        .capture_file(CaptureFileRequest {
            source_path: f1.clone(),
            doc_key: DocKey::Path(normalize_doc_path(&f1)),
            title: "doc.bin".into(),
            original_path: Some(f1.clone()),
            ext: Some("bin".into()),
            trigger: BackupTrigger::Manual,
            note: "snap2".into(),
            is_unsigned_draft: false,
            load_incomplete: false,
            sheet_names: Vec::new(),
        })
        .unwrap()
        .meta()
        .clone();

    // 1. Corrupt `catalog.json` -> list_docs & stats transparently rebuild from snapshots!
    fs::write(vault.root().join("catalog.json"), b"{corrupt json!!!").unwrap();
    let docs = vault.list_docs().unwrap();
    assert_eq!(docs.len(), 1);
    assert_eq!(docs[0].snapshot_count, 2);
    let stats = vault.rebuild_catalog().unwrap();
    assert_eq!(stats.snapshot_count, 2);

    // 2. Tamper one byte in a chunk owned exclusively by m1 -> m1 fails verification, m2 stays intact!
    let m1_manifest = read_manifest(&vault.snap_path(&m1.doc_id, &m1.snap_id).unwrap()).unwrap();
    let victim_chunk = m1_manifest.payload.unique_chunks().into_iter().next().unwrap();
    let chunk_path = vault.object_path(&victim_chunk).unwrap();
    let mut raw_chk = fs::read(&chunk_path).unwrap();
    let flip_idx = raw_chk.len() / 2;
    raw_chk[flip_idx] ^= 0xFF;
    fs::write(&chunk_path, raw_chk).unwrap();

    let v1 = vault.verify_snapshot(&m1.doc_id, &m1.snap_id).unwrap();
    assert!(!v1.ok);
    assert_eq!(v1.corrupted_chunks, vec![victim_chunk]);
    assert!(matches!(
        vault.materialize_to_temp(&m1.doc_id, &m1.snap_id),
        Err(VaultError::CorruptedChunk { .. })
    ));

    // Sibling snapshot m2 must remain completely healthy and restorable!
    let v2 = vault.verify_snapshot(&m2.doc_id, &m2.snap_id).unwrap();
    assert!(v2.ok);
    assert!(vault.materialize_to_temp(&m2.doc_id, &m2.snap_id).is_ok());

    // 3. Corrupt `vault.key` -> Vault::open returns KeyUnreadable and NEVER wipes existing data!
    let key_path = vault.root().join("vault.key");
    fs::write(&key_path, b"BADKEY00broken").unwrap();
    assert!(matches!(
        Vault::open(vault_root.clone()),
        Err(VaultError::KeyUnreadable(_))
    ));
    assert!(
        vault.snap_path(&m2.doc_id, &m2.snap_id).unwrap().is_file(),
        "unreadable vault.key must never wipe existing snapshots"
    );
}

#[test]
fn capture_workbook_sanitizes_non_ooxml_ext_and_preserves_untitled_package_revision() {
    let tmp = tempfile::tempdir().unwrap();
    let vault = Vault::open(tmp.path().join("vault")).unwrap();

    let mut wb = sample_workbook_with_date_and_formula();
    assert!(wb.path.is_none());
    assert!(wb.package_revision.snapshot(None).is_none());

    for (idx, raw_ext) in ["xlsb", "xls", "csv"].into_iter().enumerate() {
        let uid = format!("ext-case-{raw_ext}");
        let orig = tmp.path().join(format!("book_{idx}.{raw_ext}"));
        let outcome = vault
            .capture_workbook(
                &wb,
                CaptureWorkbookRequest {
                    doc_key: DocKey::Untitled(uid),
                    title: format!("book_{idx}.{raw_ext}"),
                    original_path: Some(orig),
                    ext: Some(raw_ext.to_owned()),
                    trigger: BackupTrigger::Manual,
                    note: format!("from-{raw_ext}"),
                },
            )
            .unwrap();
        let meta = outcome.meta();
        assert_eq!(
            meta.ext, "xlsx",
            "non-OOXML req.ext={raw_ext} must stage and record as valid OOXML xlsx"
        );
        assert!(
            wb.package_revision.snapshot(None).is_none(),
            "capture_workbook must not mutate untitled wb.package_revision"
        );

        let mat = vault.materialize_to_temp(&meta.doc_id, &meta.snap_id).unwrap();
        assert_eq!(mat.path().extension().and_then(|e| e.to_str()), Some("xlsx"));
        let reloaded = crate::xlsx::load(mat.path()).unwrap();
        assert_eq!(reloaded.sheets[0].get_f64(1, 1), Some(1234.5));
    }

    // Explicit xlsm extension is preserved while still keeping untitled package_revision clean.
    wb.sheets[0].set(
        0,
        2,
        Cell {
            value: Value::Text("ok".into()),
            formula: None,
        },
    );
    let m_xlsm = vault
        .capture_workbook(
            &wb,
            CaptureWorkbookRequest {
                doc_key: DocKey::Untitled("explicit-xlsm".into()),
                title: "macro.xlsm".into(),
                original_path: None,
                ext: Some("xlsm".into()),
                trigger: BackupTrigger::Manual,
                note: String::new(),
            },
        )
        .unwrap();
    assert_eq!(m_xlsm.meta().ext, "xlsm");
    assert!(wb.package_revision.snapshot(None).is_none());
}

#[test]
fn incremental_catalog_needs_retention_and_single_pass_enforce_match_disk() {
    let dir = tempfile::tempdir().unwrap();
    let vault = Vault::open(dir.path().to_path_buf()).unwrap();
    let mut wb = Workbook::new_blank();
    let mut doc_id = String::new();
    for i in 0..3u32 {
        wb.sheets[0].set(
            i,
            0,
            Cell {
                value: Value::Number((i + 1) as f64 * 100.0),
                formula: None,
            },
        );
        let out = vault
            .capture_workbook(
                &wb,
                CaptureWorkbookRequest {
                    doc_key: DocKey::Untitled("inc-cat-doc".into()),
                    title: "inc.xlsx".into(),
                    original_path: None,
                    ext: Some("xlsx".into()),
                    trigger: BackupTrigger::Manual,
                    note: format!("v{i}"),
                },
            )
            .unwrap();
        doc_id = out.meta().doc_id.clone();
    }

    // Incremental catalog object_count & total_stored_bytes must match exact disk scan.
    let (disk_cnt, disk_bytes) = scan_object_disk_usage(dir.path());
    let stats = vault.stats().unwrap();
    assert_eq!(stats.object_count, disk_cnt);
    assert_eq!(stats.total_stored_bytes, disk_bytes);

    // Under generous policy without age check, needs_retention skips exclusive GC.
    let generous = RetentionPolicy {
        max_versions_per_doc: 10,
        max_age_days: 30,
        max_total_bytes: disk_bytes.saturating_add(1024 * 1024),
    };
    assert!(!vault.needs_retention(&doc_id, &generous, false));
    assert!(vault.needs_retention(&doc_id, &generous, true));

    // Tight policy triggers needs_retention and single-pass enforce_retention evicts to exact cap.
    let tight = RetentionPolicy {
        max_versions_per_doc: 1,
        max_age_days: 30,
        max_total_bytes: 1024 * 1024 * 1024,
    };
    assert!(vault.needs_retention(&doc_id, &tight, false));
    let report = vault.enforce_retention(&tight).unwrap();
    assert_eq!(report.deleted_snapshots, 2);
    let (disk_cnt2, disk_bytes2) = scan_object_disk_usage(dir.path());
    let stats2 = vault.stats().unwrap();
    assert_eq!(stats2.snapshot_count, 1);
    assert_eq!(stats2.object_count, disk_cnt2);
    assert_eq!(stats2.total_stored_bytes, disk_bytes2);
    assert_eq!(report.remaining_stored_bytes, disk_bytes2);
    assert!(!vault.needs_retention(&doc_id, &tight, false));
}

fn inject_media_parts_with_method(
    xlsx_path: &Path,
    parts: &[(&str, &[u8], CompressionMethod)],
) {
    let original = fs::read(xlsx_path).unwrap();
    let mut src = ZipArchive::new(io::Cursor::new(original)).unwrap();
    let mut out = Vec::new();
    {
        let mut zw = ZipWriter::new(io::Cursor::new(&mut out));
        for i in 0..src.len() {
            let entry = src.by_index_raw(i).unwrap();
            zw.raw_copy_file(entry).unwrap();
        }
        for &(media_name, payload, method) in parts {
            let opts = match method {
                CompressionMethod::Stored => {
                    SimpleFileOptions::default().compression_method(CompressionMethod::Stored)
                }
                _ => SimpleFileOptions::default()
                    .compression_method(CompressionMethod::Deflated)
                    .compression_level(Some(1)),
            };
            zw.start_file(media_name, opts).unwrap();
            zw.write_all(payload).unwrap();
        }
        zw.finish().unwrap();
    }
    fs::write(xlsx_path, out).unwrap();
}

#[test]
fn media_parts_use_large_chunks_single_pass_dedup_and_bit_exact_restore() {
    let tmp = tempfile::tempdir().unwrap();
    let vault = Vault::open(tmp.path().join("vault")).unwrap();
    let book_path = tmp.path().join("media_large_chunks.xlsx");

    let mut wb = sample_workbook_with_date_and_formula();
    crate::xlsx::save_atomic(&book_path, &wb).unwrap();

    let jpg_1500k = pseudo_random_bytes(1500 * 1024, 0xCAFE_0001);
    let png_2500k = pseudo_random_bytes(2500 * 1024, 0xCAFE_0002);
    inject_media_parts_with_method(
        &book_path,
        &[
            ("xl/media/photo_1500k.jpg", &jpg_1500k, CompressionMethod::Stored),
            ("xl/media/photo_2500k.png", &png_2500k, CompressionMethod::Deflated),
        ],
    );
    wb = crate::xlsx::load(&book_path).unwrap();

    let first = vault
        .capture_file(save_request(&book_path, BackupTrigger::PostSave))
        .unwrap();
    assert!(first.is_created());
    let m1 = first.meta().clone();

    let SnapshotPayload::OoxmlParts { entries } = saved_payload(&vault, &first) else {
        panic!("PostSave of 4 MiB media workbook must produce OoxmlParts");
    };
    let jpg_ref = entries
        .iter()
        .find(|e| e.name == "xl/media/photo_1500k.jpg")
        .expect("jpg part present");
    let png_ref = entries
        .iter()
        .find(|e| e.name == "xl/media/photo_2500k.png")
        .expect("png part present");
    assert_eq!(
        jpg_ref.chunks.len(),
        1,
        "1.5 MiB incompressible JPEG must be stored as 1 chunk (not ~24 64 KiB FastCDC chunks)"
    );
    assert_eq!(
        png_ref.chunks.len(),
        2,
        "2.5 MiB incompressible PNG must be stored as 2 chunks (2 MiB + 0.5 MiB)"
    );

    let report = vault.verify_snapshot(&m1.doc_id, &m1.snap_id).unwrap();
    assert!(report.ok, "verify_snapshot failed: {:?}", report.detail);
    let restored = vault.materialize_to_temp(&m1.doc_id, &m1.snap_id).unwrap();
    assert_eq!(
        crate::xlsx::read_part(restored.path(), "xl/media/photo_1500k.jpg").unwrap(),
        jpg_1500k
    );
    assert_eq!(
        crate::xlsx::read_part(restored.path(), "xl/media/photo_2500k.png").unwrap(),
        png_2500k
    );

    // Edit one cell and re-save: parent_map must reuse both Stored and Deflated media parts
    // via exact single-pass `raw_hint_sha256` with zero decompression and near-zero added bytes.
    wb.sheets[0].set(
        1,
        1,
        Cell {
            value: Value::Number(8888.0),
            formula: None,
        },
    );
    crate::xlsx::save_atomic(&book_path, &wb).unwrap();
    let second = vault
        .capture_file(save_request(&book_path, BackupTrigger::PostSave))
        .unwrap();
    assert!(second.is_created());
    let m2 = second.meta();
    assert!(
        m2.added_bytes < 64 * 1024,
        "unchanged 4 MiB media must dedup cleanly on next save: added={}",
        m2.added_bytes
    );
    assert!(
        m2.reused_bytes >= (jpg_1500k.len() + png_2500k.len()) as u64,
        "both Stored and Deflated media parts must reuse parent chunks: reused={}",
        m2.reused_bytes
    );
}

#[test]
fn large_media_presave_fast_path_local_source_lock_timeout_and_corruption_guard() {
    let tmp = tempfile::tempdir().unwrap();
    let vault = Vault::open(tmp.path().join("vault")).unwrap();
    let logical_path = tmp.path().join("smb_media_heavy.xlsx");

    let wb = sample_workbook_with_date_and_formula();
    crate::xlsx::save_atomic(&logical_path, &wb).unwrap();

    // Build an 18 MiB media-heavy workbook (>= LARGE_MEDIA_PACKAGE_BYTES = 16 MiB)
    // with tiny worksheet XML (~1 KiB) so the old worksheet-only heuristic would have missed it.
    let img_payloads: Vec<(String, Vec<u8>)> = (0..12u64)
        .map(|i| {
            (
                format!("xl/media/pic_{i}.jpg"),
                pseudo_random_bytes(1536 * 1024, 0xBEEF_0000 + i),
            )
        })
        .collect();
    let part_refs: Vec<(&str, &[u8], CompressionMethod)> = img_payloads
        .iter()
        .map(|(n, d)| (n.as_str(), d.as_slice(), CompressionMethod::Stored))
        .collect();
    inject_media_parts_with_method(&logical_path, &part_refs);

    let full_bytes = fs::read(&logical_path).unwrap();
    assert!(full_bytes.len() as u64 > LARGE_MEDIA_PACKAGE_BYTES);
    let digest: [u8; 32] = Sha256::digest(&full_bytes).into();

    // Copy to a simulated local NVMe `%TEMP%` retained package and delete logical SMB target
    // to prove `capture_before_manual_save` reads exclusively from `LocalPackageSource`.
    let local_temp = tmp.path().join("temp_retained_base.xlsx");
    fs::write(&local_temp, &full_bytes).unwrap();
    fs::remove_file(&logical_path).unwrap();
    let local_src = LocalPackageSource::from_borrowed_path(local_temp.clone(), digest);

    let req = || save_request(&logical_path, BackupTrigger::PreSave);

    // 1. Cold first manual PreSave hits single-pass 2 MiB RawChunks fast path (<= 10 chunks, not ~290).
    let first = vault
        .capture_before_manual_save(req(), Some(digest), Some(&local_src))
        .expect("large media PreSave must succeed from verified local retained copy");
    assert!(first.is_created());
    assert_eq!(first.meta().doc_id, doc_id_for_path(&logical_path));
    assert_eq!(first.meta().sheet_names, vec!["总账", "明细"]);
    let SnapshotPayload::RawChunks { chunks } = saved_payload(&vault, &first) else {
        panic!("cold >=16 MiB media-heavy PreSave must use byte-exact RawChunks fast path");
    };
    assert!(
        chunks.len() <= 12,
        "18 MiB media-heavy first checkpoint must use 2 MiB chunks (<= 12 chunks), got {}",
        chunks.len()
    );
    let mat = vault
        .materialize_to_temp(&first.meta().doc_id, &first.meta().snap_id)
        .unwrap();
    assert_eq!(fs::read(mat.path()).unwrap(), full_bytes);

    // 2. Warm manual PreSave with matching expected digest hits Unchanged without touching absent SMB target.
    let second = vault
        .capture_before_manual_save(req(), Some(digest), Some(&local_src))
        .unwrap();
    assert!(!second.is_created());
    assert_eq!(second.meta().snap_id, first.meta().snap_id);

    // 3. Contended exclusive gc.lock must fail promptly with Busy instead of hanging Ctrl+S.
    let gc_guard = vault.gc_lock_exclusive().unwrap();
    let t0 = std::time::Instant::now();
    let busy = vault.capture_before_manual_save(req(), Some(digest), Some(&local_src));
    assert!(
        t0.elapsed() < std::time::Duration::from_millis(500),
        "manual PreSave must bound lock wait under exclusive gc.lock"
    );
    assert!(matches!(busy, Err(VaultError::Busy)));
    drop(gc_guard);

    // 4. Corrupted >=16 MiB media-heavy ZIP with mismatched expected digest must enforce CRC and fail closed!
    let corrupt_path = tmp.path().join("corrupt_media_heavy.xlsx");
    let mut damaged = full_bytes.clone();
    let probe = &img_payloads[0].1[..64];
    let pos = damaged.windows(probe.len()).position(|w| w == probe).unwrap();
    damaged[pos] ^= 0xFF;
    fs::write(&corrupt_path, damaged).unwrap();
    let mut wrong_expected = digest;
    wrong_expected[0] ^= 0xAA;
    let corrupt_req = save_request(&corrupt_path, BackupTrigger::PreSave);
    assert!(
        vault
            .capture_before_manual_save(corrupt_req, Some(wrong_expected), None)
            .is_err(),
        "corrupted >=16 MiB media-heavy ZIP with mismatched expected digest must fail closed"
    );
    assert!(
        vault
            .list_snapshots(&doc_id_for_path(&corrupt_path))
            .unwrap()
            .is_empty(),
        "rejected corrupt ZIP must not publish any snapshot"
    );
}
