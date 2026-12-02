use cfb::{CompoundFile, Version};
use sheetcore::cfb::{Compound, parse_biff_container_bytes, read_biff_container_file};
use std::io::{Cursor, Write};

#[path = "support/stress.rs"]
mod stress;

#[test]
fn workbook_stream_uses_its_storage_path() {
    let mut file = CompoundFile::create(Cursor::new(Vec::new())).unwrap();
    file.create_storage("/Archive").unwrap();
    file.create_stream("/Archive/EncryptedPackage").unwrap();
    file.create_stream("/Archive/Workbook")
        .unwrap()
        .write_all(b"old")
        .unwrap();
    file.create_stream("/Workbook")
        .unwrap()
        .write_all(b"current")
        .unwrap();
    let raw = file.into_inner().into_inner();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plain.xls");
    std::fs::write(&path, &raw).unwrap();
    assert!(!sheetcore::cfb::has_encrypted_package_file(&path));
    let compound = Compound::open(raw.clone()).unwrap();
    assert_eq!(
        compound.stream_by_path("Workbook").as_deref(),
        Some(&b"current"[..])
    );
    assert_eq!(
        compound.stream_by_path("Archive/Workbook").as_deref(),
        Some(&b"old"[..])
    );
    assert!(compound.stream_by_path("Other/Workbook").is_none());
    assert_eq!(parse_biff_container_bytes(&raw).unwrap().stream, b"current");
}

#[test]
fn ole_writer_payload_matches_both_container_readers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("regular.xls");
    let len = stress::count("CELLAN_STRESS_CFB_MIB", 1) * 1024 * 1024 + 1;
    let mut data = vec![0x35; len];
    for (i, byte) in data.iter_mut().step_by(509).enumerate() {
        *byte = i as u8;
    }
    sheetcore::ole_write::write(&path, &data).unwrap();
    // The public file entry point switches to streaming above 64 MiB.
    let file = read_biff_container_file(&path, false).unwrap();
    assert_eq!(file.stream.len(), data.len());
    assert!(file.stream == data);
    drop(file);
    let raw = std::fs::read(&path).unwrap();
    let memory = parse_biff_container_bytes(&raw).unwrap();
    assert_eq!(memory.stream.len(), data.len());
    assert!(memory.stream == data);
}

#[test]
fn partial_file_writes_never_report_a_complete_workbook() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("partial.xls");
    sheetcore::ole_write::write(&path, &[0x35; 10_501]).unwrap();
    let raw = std::fs::read(&path).unwrap();
    for seed in 0..stress::count("CELLAN_STRESS_SEEDS", 4) {
        let mut rng = stress::Rng::new(seed);
        for step in 0..stress::count("CELLAN_STRESS_STEPS", 8) {
            // This writer puts the workbook last. Removing at least one entire
            // sector always removes workbook bytes, even with trailing padding.
            let cut = rng.below(raw.len() - 511);
            let partial = &raw[..cut];
            assert!(
                parse_biff_container_bytes(partial).is_none(),
                "seed={seed} step={step} cut={cut}"
            );
            if let Ok(compound) = Compound::open(partial.to_vec()) {
                assert!(
                    compound.stream_by_path("Workbook").is_none(),
                    "seed={seed} step={step} cut={cut}"
                );
            }
            if step == 0 {
                std::fs::write(&path, partial).unwrap();
                assert!(read_biff_container_file(&path, false).is_none());
            }
        }
    }
}

#[test]
fn cfb_seeded_stream_roundtrips() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("roundtrip.xls");
    for seed in 0..stress::count("CELLAN_STRESS_SEEDS", 4) {
        let mut rng = stress::Rng::new(seed);
        let version = if seed % 2 == 0 {
            Version::V3
        } else {
            Version::V4
        };
        let stream = if seed % 3 == 0 { "Book" } else { "Workbook" };
        let mut file = CompoundFile::create_with_version(version, Cursor::new(Vec::new())).unwrap();
        file.create_storage("/Archive").unwrap();
        let archive_path = format!("/Archive/{stream}");
        let archive = [seed as u8; 61];
        file.create_stream(&archive_path)
            .unwrap()
            .write_all(&archive)
            .unwrap();
        for step in 0..stress::count("CELLAN_STRESS_STEPS", 8) {
            // Cross regular/mini allocation, directory growth, sector padding and reuse.
            let size = [0, 1, 63, 64, 65, 511, 512, 513, 4095, 4096, 4097, 12_091][rng.below(12)];
            let mut data = vec![0; size];
            for bytes in data.chunks_mut(8) {
                bytes.copy_from_slice(&rng.next().to_le_bytes()[..bytes.len()]);
            }
            file.create_stream(stream)
                .unwrap()
                .write_all(&data)
                .unwrap();
            let extra = format!("/Tag{}", rng.below(12));
            file.create_stream(&extra)
                .unwrap()
                .write_all(&archive)
                .unwrap();
            let raw = file.into_inner().into_inner();
            let parsed = parse_biff_container_bytes(&raw).unwrap();
            assert_eq!(parsed.stream_name, stream, "seed={seed} step={step}");
            assert!(parsed.has_extra_entries);
            assert_eq!(parsed.stream, data, "stream seed={seed} step={step}");
            let compound = Compound::open(raw.clone()).unwrap();
            assert_eq!(
                compound.stream_by_path(stream).unwrap(),
                data,
                "compound seed={seed} step={step}"
            );
            assert_eq!(compound.stream_by_path(&archive_path).unwrap(), archive);
            if step == 0 {
                std::fs::write(&path, &raw).unwrap();
                assert_eq!(read_biff_container_file(&path, false).unwrap().stream, data);
            }
            file = CompoundFile::open(Cursor::new(raw)).unwrap();
        }
    }
}
