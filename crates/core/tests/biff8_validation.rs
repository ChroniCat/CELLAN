use sheetcore::dv::{DataValidation, DvKind, DvOp, DvStyle};
use sheetcore::model::{Cell, Value, Workbook};
use sheetcore::{structural, xls_read, xlsx};
use std::{io::Read, path::Path};
#[path = "support/stress.rs"]
mod stress;

fn stream(path: &Path) -> Vec<u8> {
    let mut bytes = Vec::new();
    cfb::open(path)
        .unwrap()
        .open_stream("/Workbook")
        .unwrap()
        .read_to_end(&mut bytes)
        .unwrap();
    bytes
}

fn records(mut input: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    std::iter::from_fn(move || {
        if input.len() < 4 {
            return None;
        }
        let tag = u16::from_le_bytes(input[..2].try_into().unwrap());
        let len = usize::from(u16::from_le_bytes(input[2..4].try_into().unwrap()));
        if tag == 0 && len == 0 {
            return None;
        }
        let (value, next) = input[4..].split_at(len);
        input = next;
        Some((tag, value))
    })
}

fn char_font(bytes: &[u8]) -> &[u8] {
    // This fixture has one rich string with two UTF-16 code units and one format run.
    let sst = records(bytes).find(|r| r.0 == 0xfc).unwrap().1;
    assert_eq!(&sst[..8], &[1, 0, 0, 0, 1, 0, 0, 0]);
    assert_eq!(&sst[8..13], &[2, 0, 9, 1, 0]);
    assert_eq!(&sst[13..19], &[0xe5, 0x65, 0x2c, 0x67, 1, 0]);
    let font = usize::from(u16::from_le_bytes(sst[19..21].try_into().unwrap()));
    let font = records(bytes)
        .filter(|r| r.0 == 0x31)
        .nth(font - usize::from(font > 4))
        .unwrap()
        .1;
    assert_eq!((font[10], font[12]), (2, 134));
    font
}

#[test]
fn gb2312_list_saves_over_original_and_as_after_a_structural_edit_without_office() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("source.xls");
    std::fs::write(
        &src,
        include_bytes!("fixtures/office-compat/gb2312-double-underline-validation.xls"),
    )
    .unwrap();
    let original = stream(&src);
    let (mut book, diag) = xlsx::load_diag(&src).unwrap();
    assert!(!diag.has_fatal(), "{}", diag.summary());
    assert!(book.office_source.is_none() && book.biff8_source.is_none());
    let mut rule = book.sheets[0].dv[0].clone();
    assert_eq!(rule.f1, "\"Yes,No\"");
    assert_eq!(rule.ranges, [(1, 1, 1, 1)]);
    book.sheets[0].set(
        0,
        1,
        Cell {
            value: Value::Number(43.),
            formula: None,
        },
    );
    structural::apply_structural_wb(
        &mut book,
        0,
        &structural::Structural::InsertRows { at: 0, n: 1 },
    );
    rule.ranges = vec![(2, 1, 2, 1)];
    for target in [dir.path().join("new.xls"), src] {
        xlsx::save_atomic(&target, &book).unwrap();
        let bytes = stream(&target);
        assert_eq!(char_font(&original), char_font(&bytes));
        let dv = records(&bytes).find(|r| r.0 == 0x1be).unwrap().1;
        assert_eq!(&dv[..4], &[0x83, 0x01, 0x0c, 0]);
        assert!(dv.windows(9).any(|w| w == b"\x17\x06\0Yes\0No"));
        assert_eq!(&dv[dv.len() - 10..], &[1, 0, 2, 0, 2, 0, 1, 0, 1, 0]);
        let (reopened, diag) = xlsx::load_diag(&target).unwrap();
        assert!(!diag.has_fatal(), "{}", diag.summary());
        assert_eq!(reopened.sheets[0].dv, [rule.clone()]);
        assert_eq!(reopened.sheets[0].value(1, 1), Value::Number(43.));
        assert_eq!(reopened.sheets[0].value(1, 0), Value::Text("日本".into()));
    }
}

#[test]
fn custom_relative_and_absolute_list_match_excel_generated_tokens() {
    let dir = tempfile::tempdir().unwrap();
    let mut book = Workbook::new_blank();
    book.sheets[0].dv = vec![
        DataValidation {
            kind: DvKind::Custom,
            ranges: vec![(4, 2, 6, 2)],
            f1: "MOD(B5,2)=0".into(),
            ..Default::default()
        },
        DataValidation {
            kind: DvKind::List,
            ranges: vec![(7, 4, 8, 4)],
            f1: "$A$1:$A$3".into(),
            ..Default::default()
        },
    ];
    let path = dir.path().join("formulas.xls");
    xlsx::save_atomic(&path, &book).unwrap();
    let bytes = stream(&path);
    let rules: Vec<_> = records(&bytes)
        .filter(|r| r.0 == 0x1be)
        .map(|r| r.1)
        .collect();
    // These spans were independently observed in Microsoft's Excel 16.0 BIFF output.
    let custom = [
        0x4c, 0, 0, 0xff, 0xc0, 0x1e, 2, 0, 0x41, 0x27, 0, 0x1e, 0, 0, 0x0b,
    ];
    let list = [0x25, 0, 0, 2, 0, 0, 0, 0, 0];
    fn first_formula(rule: &[u8]) -> &[u8] {
        let mut data = &rule[4..];
        for _ in 0..4 {
            let characters = usize::from(u16::from_le_bytes(data[..2].try_into().unwrap()));
            data = &data[3 + characters * (1 + usize::from(data[2] & 1))..];
        }
        let cce = usize::from(u16::from_le_bytes(data[..2].try_into().unwrap()));
        &data[4..4 + cce]
    }
    assert_eq!(first_formula(rules[0]), custom);
    assert_eq!(first_formula(rules[1]), list);
    let (reopened, diag) = xlsx::load_diag(&path).unwrap();
    assert!(!diag.has_fatal(), "{}", diag.summary());
    assert_eq!(reopened.sheets[0].dv, book.sheets[0].dv);
}

#[test]
fn seeded_validation_rules_round_trip_with_flags_messages_formulas_and_multi_ranges() {
    let seeds = stress::count("CELLAN_STRESS_SEEDS", 4);
    let steps = stress::count("CELLAN_STRESS_STEPS", 12);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rules.xls");
    for seed in 0..seeds {
        let mut rng = stress::Rng::new(seed);
        let mut book = Workbook::new_blank();
        for n in 0..steps {
            let r = (rng.below(1024) + 2) as u32;
            let c = (rng.below(100) + 1) as u32;
            let kind = [
                DvKind::Any,
                DvKind::Whole,
                DvKind::Decimal,
                DvKind::List,
                DvKind::Date,
                DvKind::Time,
                DvKind::TextLength,
                DvKind::Custom,
            ][rng.below(8)];
            let op = [
                DvOp::Between,
                DvOp::NotBetween,
                DvOp::Equal,
                DvOp::NotEqual,
                DvOp::Greater,
                DvOp::Less,
                DvOp::GreaterEq,
                DvOp::LessEq,
            ][rng.below(8)];
            let extra = (rng.below(6) + 1) as u32;
            let first = match kind {
                DvKind::Any => String::new(),
                DvKind::List if n % 2 == 0 => "\"北,South,😀\"".to_owned(),
                DvKind::List => "$A$1:$A$3".to_owned(),
                DvKind::Custom => format!("MOD($A{},2)=0", r + 1),
                _ => format!("{}", rng.below(24)),
            };
            let f2 = if op.needs_pair()
                && !matches!(kind, DvKind::List | DvKind::Any | DvKind::Custom)
            {
                "88".into()
            } else {
                String::new()
            };
            book.sheets[0].dv.push(DataValidation {
                ranges: vec![(r, c, r + extra, c), (r + 31, c + 1, r + 35, c + 2)],
                kind,
                op,
                f1: first,
                f2,
                error_style: [DvStyle::Stop, DvStyle::Warning, DvStyle::Information][rng.below(3)],
                allow_blank: rng.below(2) == 1,
                show_dropdown: rng.below(2) == 1,
                show_prompt: rng.below(2) == 1,
                show_error: rng.below(2) == 1,
                prompt_title: "输入".into(),
                error_title: "范围".into(),
                prompt_msg: format!("序号 {n} 😀"),
                error_msg: format!("é {seed}"),
                multi_select: false,
                pill_style: false,
                option_colors: Vec::new(),
                cascade_clear: false,
            });
        }
        // Use a new target so a previous seed's workbook revision cannot enter this comparison.
        let file = path.with_file_name(format!("rules-{seed}.xls"));
        xlsx::save_atomic(&file, &book).unwrap();
        let (reopened, diag) = xlsx::load_diag(&file).unwrap();
        assert!(!diag.has_fatal(), "seed {seed}: {}", diag.summary());
        assert_eq!(reopened.sheets[0].dv, book.sheets[0].dv, "seed {seed}");
    }
}

#[test]
fn validation_formulas_follow_rows_on_their_target_sheet_after_a_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("two-sheet.xls");
    let mut book = Workbook::new_blank();
    book.sheets.push(sheetcore::model::Sheet::new("Choices"));
    book.sheets[0].dv = vec![
        DataValidation {
            ranges: vec![(4, 2, 6, 2)],
            kind: DvKind::Custom,
            f1: "MOD(B5,2)=0".into(),
            ..Default::default()
        },
        DataValidation {
            ranges: vec![(7, 4, 8, 4)],
            kind: DvKind::List,
            f1: "Choices!$A$1:$A$3".into(),
            ..Default::default()
        },
    ];
    xlsx::save_atomic(&path, &book).unwrap();
    let (mut loaded, diag) = xlsx::load_diag(&path).unwrap();
    assert!(!diag.has_fatal(), "{}", diag.summary());
    assert_eq!(loaded.sheets[0].dv, book.sheets[0].dv);
    let insert = structural::Structural::InsertRows { at: 0, n: 2 };
    structural::apply_structural_wb(&mut loaded, 0, &insert);
    structural::apply_structural_wb(&mut loaded, 1, &insert);
    xlsx::save_atomic(&path, &loaded).unwrap();
    let (back, diag) = xlsx::load_diag(&path).unwrap();
    assert!(!diag.has_fatal(), "{}", diag.summary());
    let rules = &back.sheets[0].dv;
    assert_eq!(rules[0].ranges, [(6, 2, 8, 2)]);
    assert_eq!(rules[0].f1, "MOD(B7,2)=0");
    assert_eq!(rules[1].ranges, [(9, 4, 10, 4)]);
    assert_eq!(rules[1].f1, "Choices!$A$3:$A$5");
}

#[test]
fn incomplete_dval_or_unmodeled_ime_raises_a_native_diagnostic() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("valid.xls");
    std::fs::write(
        &path,
        include_bytes!("fixtures/office-compat/gb2312-double-underline-validation.xls"),
    )
    .unwrap();
    let source = stream(&path);
    for (tag, at, value) in [(0x1b2, 14, 2), (0x1b2, 10, 1), (0x1be, 1, 5)] {
        let mut bytes = source.clone();
        let b = records(&bytes).find(|r| r.0 == tag).unwrap().1;
        let offset = b.as_ptr() as usize - bytes.as_ptr() as usize;
        bytes[offset + at] = value;
        let loaded = xls_read::load_biff_fast_stream(&path, &bytes, false, None).unwrap();
        assert!(loaded.missing_features.contains(&"数据验证"));
    }
}

fn write_patched_dval_xls(path: &Path, patch: impl FnOnce(&mut [u8])) {
    use std::io::Write;
    std::fs::write(
        path,
        include_bytes!("fixtures/office-compat/gb2312-double-underline-validation.xls"),
    )
    .unwrap();
    let mut wb_bytes = stream(path);
    let dval = records(&wb_bytes).find(|r| r.0 == 0x1b2).unwrap().1;
    let offset = dval.as_ptr() as usize - wb_bytes.as_ptr() as usize;
    let len = dval.len();
    patch(&mut wb_bytes[offset..offset + len]);
    let mut cf = cfb::open_rw(path).unwrap();
    let mut s = cf.open_stream("/Workbook").unwrap();
    s.set_len(0).unwrap();
    s.write_all(&wb_bytes).unwrap();
    drop(s);
    cf.flush().unwrap();
}

#[test]
fn dval_cached_flag_loads_cleanly_and_roundtrips_without_diagnostics() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cached-dval.xls");
    // Real Excel/WPS files emit wDValFlags = 0x0004 (fWNSCached) with zeroed prompt
    // position and idObj = 0xFFFFFFFF.
    write_patched_dval_xls(&path, |dval| {
        assert_eq!(dval.len(), 18);
        dval[0..2].copy_from_slice(&0x0004u16.to_le_bytes());
    });

    let bytes = stream(&path);
    let fast = xls_read::load_biff_fast_stream(&path, &bytes, false, None).unwrap();
    assert!(
        !fast.missing_features.contains(&"数据验证"),
        "unexpected missing features: {:?}",
        fast.missing_features
    );
    assert_eq!(fast.workbook.sheets[0].dv.len(), 1);
    assert_eq!(fast.workbook.sheets[0].dv[0].f1, "\"Yes,No\"");
    assert_eq!(fast.workbook.sheets[0].dv[0].ranges, [(1, 1, 1, 1)]);

    let (wb, diag) = xlsx::load_diag(&path).unwrap();
    assert!(!diag.has_fatal(), "{}", diag.summary());
    assert!(wb.biff8_source.is_none() && wb.office_source.is_none());
    assert_eq!(wb.sheets[0].dv.len(), 1);
    assert_eq!(wb.sheets[0].dv[0].f1, "\"Yes,No\"");
    assert_eq!(wb.sheets[0].dv[0].ranges, [(1, 1, 1, 1)]);

    let saved = dir.path().join("roundtrip.xls");
    xlsx::save_atomic(&saved, &wb).unwrap();
    let (reopened, diag) = xlsx::load_diag(&saved).unwrap();
    assert!(!diag.has_fatal(), "{}", diag.summary());
    assert_eq!(reopened.sheets[0].dv, wb.sheets[0].dv);
}

#[test]
fn dval_unsupported_flags_position_and_obj_remain_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let base_path = dir.path().join("base.xls");
    std::fs::write(
        &base_path,
        include_bytes!("fixtures/office-compat/gb2312-double-underline-validation.xls"),
    )
    .unwrap();
    let source = stream(&base_path);
    let dval_offset = {
        let dval = records(&source).find(|r| r.0 == 0x1b2).unwrap().1;
        dval.as_ptr() as usize - source.as_ptr() as usize
    };

    let cases: [(&str, fn(&mut [u8])); 10] = [
        ("fWnClosed (0x0001)", |d| d[0..2].copy_from_slice(&0x0001u16.to_le_bytes())),
        ("fWnPinned (0x0002)", |d| d[0..2].copy_from_slice(&0x0002u16.to_le_bytes())),
        ("fWnClosed|fWNSCached (0x0005)", |d| d[0..2].copy_from_slice(&0x0005u16.to_le_bytes())),
        ("fWnPinned|fWNSCached (0x0006)", |d| d[0..2].copy_from_slice(&0x0006u16.to_le_bytes())),
        ("reserved bit (0x0008)", |d| d[0..2].copy_from_slice(&0x0008u16.to_le_bytes())),
        ("high-byte bit (0x0400)", |d| d[0..2].copy_from_slice(&0x0400u16.to_le_bytes())),
        ("non-zero xLeft with fWNSCached", |d| {
            d[0..2].copy_from_slice(&0x0004u16.to_le_bytes());
            d[2..6].copy_from_slice(&12u32.to_le_bytes());
        }),
        ("non-zero yTop with fWNSCached", |d| {
            d[0..2].copy_from_slice(&0x0004u16.to_le_bytes());
            d[6..10].copy_from_slice(&34u32.to_le_bytes());
        }),
        ("non-0xFFFFFFFF idObj with fWNSCached", |d| {
            d[0..2].copy_from_slice(&0x0004u16.to_le_bytes());
            d[10..14].copy_from_slice(&7u32.to_le_bytes());
        }),
        ("zero idObj", |d| d[10..14].copy_from_slice(&0u32.to_le_bytes())),
    ];

    for (label, mutate) in cases {
        let mut bytes = source.clone();
        mutate(&mut bytes[dval_offset..dval_offset + 18]);
        let loaded = xls_read::load_biff_fast_stream(&base_path, &bytes, false, None).unwrap();
        assert!(
            loaded.missing_features.contains(&"数据验证"),
            "{label} must flag 数据验证 as unmodeled"
        );
        assert!(
            loaded.workbook.sheets[0].dv.is_empty(),
            "{label} must not decode rules under an unmodeled DVal"
        );
    }

    // Confirm preflight/load_diag also treats fWnClosed and non-zero xLeft as unmodeled.
    for (name, mutate) in [
        ("closed.xls", (|d: &mut [u8]| d[0..2].copy_from_slice(&0x0001u16.to_le_bytes())) as fn(&mut [u8])),
        ("xleft.xls", (|d: &mut [u8]| {
            d[0..2].copy_from_slice(&0x0004u16.to_le_bytes());
            d[2..6].copy_from_slice(&1u32.to_le_bytes());
        }) as fn(&mut [u8])),
    ] {
        let p = dir.path().join(name);
        write_patched_dval_xls(&p, mutate);
        let (wb, diag) = xlsx::load_diag(&p).unwrap();
        assert!(diag.has_fatal(), "{name} must raise a fatal diagnostic");
        assert!(
            diag.problems.iter().any(|prob| prob.detail.contains("数据验证")),
            "{name} diagnostic should mention 数据验证: {}",
            diag.summary()
        );
        assert!(wb.sheets[0].dv.is_empty());
    }
}

const PROPERTY_STREAMS: [&str; 2] = [
    "/\u{5}SummaryInformation",
    "/\u{5}DocumentSummaryInformation",
];

fn with_excel_properties(path: &Path) {
    use std::io::{Cursor, Write};
    std::fs::write(
        path,
        include_bytes!("fixtures/office-compat/gb2312-double-underline-validation.xls"),
    )
    .unwrap();
    let mut excel = cfb::CompoundFile::open(Cursor::new(
        include_bytes!("fixtures/real_excel.xls").as_slice(),
    ))
    .unwrap();
    let mut mixed = cfb::open_rw(path).unwrap();
    for name in PROPERTY_STREAMS {
        let mut properties = Vec::new();
        excel
            .open_stream(name)
            .unwrap()
            .read_to_end(&mut properties)
            .unwrap();
        assert!(properties.len() >= 48 && properties[48..].iter().any(|b| *b != 0));
        mixed
            .create_stream(name)
            .unwrap()
            .write_all(&properties)
            .unwrap();
    }
    mixed.flush().unwrap();
}

fn properties(path: &Path) -> [Vec<u8>; 2] {
    let mut cfb = cfb::open(path).unwrap();
    PROPERTY_STREAMS.map(|name| {
        let mut bytes = Vec::new();
        cfb.open_stream(name)
            .unwrap()
            .read_to_end(&mut bytes)
            .unwrap();
        bytes
    })
}

#[test]
fn validation_workbook_with_excel_document_properties_retains_its_container_offline() {
    let scratch = tempfile::tempdir().unwrap();
    let path = scratch.path().join("properties.xls");
    with_excel_properties(&path);
    let before = properties(&path);
    let (mut wb, diag) = xlsx::load_diag(&path).unwrap();
    assert!(
        !diag.has_fatal()
            && wb.biff8_source.is_none()
            && wb
                .office_source
                .as_ref()
                .is_some_and(|s| s.is_fast_native()),
        "{}",
        diag.summary()
    );
    wb.sheets[0].set(
        0,
        1,
        Cell {
            value: Value::Number(43.),
            formula: None,
        },
    );
    let first = xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
    first.apply_to(&mut wb);
    assert_eq!(properties(&path), before);
    assert_eq!(
        xls_read::load(&path).unwrap().sheets[0].value(0, 1),
        Value::Number(43.)
    );
    let unshifted = std::fs::read(&path).unwrap();
    structural::apply_structural_wb(
        &mut wb,
        0,
        &structural::Structural::InsertRows { at: 0, n: 1 },
    );
    let copy = scratch.path().join("copy.xls");
    xlsx::save_atomic(&copy, &wb).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), unshifted);
    let second = xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
    second.apply_to(&mut wb);
    for saved in [&copy, &path] {
        assert_eq!(properties(saved), before);
        let (reopened, diag) = xlsx::load_diag(saved).unwrap();
        assert!(!diag.has_fatal(), "{}", diag.summary());
        assert_eq!(reopened.sheets[0].value(1, 1), Value::Number(43.));
        assert_eq!(reopened.sheets[0].dv[0].ranges, [(2, 1, 2, 1)]);
        assert_eq!(reopened.sheets[0].dv[0].f1, "\"Yes,No\"");
        assert_eq!(char_font(&stream(saved))[12], 134);
    }
    wb.sheets[0].set(
        1,
        1,
        Cell {
            value: Value::Number(44.),
            formula: None,
        },
    );
    xlsx::save_atomic(&path, &wb).unwrap();
    assert_eq!(properties(&path), before);
    assert_eq!(
        xls_read::load(&path).unwrap().sheets[0].value(1, 1),
        Value::Number(44.)
    );
}

#[test]
fn opaque_cfb_sibling_keeps_structural_edits_on_the_restricted_offline_path() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("private.xls");
    with_excel_properties(&path);
    {
        let mut package = cfb::open_rw(&path).unwrap();
        package
            .create_stream("/PrivateAttachment")
            .unwrap()
            .write_all(b"fixture")
            .unwrap();
        package.flush().unwrap();
    }
    let original = std::fs::read(&path).unwrap();
    let (mut wb, diag) = xlsx::load_diag(&path).unwrap();
    assert!(wb.office_source.is_none() && wb.biff8_source.is_some() && diag.has_fatal());
    structural::apply_structural_wb(
        &mut wb,
        0,
        &structural::Structural::InsertRows { at: 0, n: 1 },
    );
    assert!(xlsx::save_atomic(&path, &wb).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), original);
}

#[test]
#[cfg(windows)]
#[ignore = "requires desktop Excel, run separately using --ignored"]
fn excel_structural_save_of_validation_workbook_preserves_real_ole_properties() {
    let scratch = tempfile::tempdir().unwrap();
    let path = scratch.path().join("properties.xls");
    with_excel_properties(&path);
    let before = properties(&path);
    let offline_path = scratch.path().join("opened-offline.xls");
    with_excel_properties(&offline_path);
    let mut offline = xlsx::load(&offline_path).unwrap();
    assert!(offline.office_source.as_ref().unwrap().is_fast_native());
    sheetcore::office_compat::enable();
    let (mut wb, diag) = xlsx::load_diag(&path).unwrap();
    assert!(
        !diag.has_fatal()
            && wb
                .office_source
                .as_ref()
                .is_some_and(|s| !s.is_fast_native()),
        "{}",
        diag.summary()
    );
    wb.sheets[0].set(
        0,
        1,
        Cell {
            value: Value::Number(43.),
            formula: None,
        },
    );
    structural::apply_structural_wb(
        &mut wb,
        0,
        &structural::Structural::InsertRows { at: 0, n: 1 },
    );
    xlsx::save_atomic(&path, &wb).unwrap();
    assert_eq!(properties(&path), before);
    let reopened = xls_read::load(&path).unwrap();
    assert_eq!(reopened.sheets[0].value(1, 1), Value::Number(43.));
    assert_eq!(reopened.sheets[0].dv[0].ranges, [(2, 1, 2, 1)]);
    assert_eq!(reopened.sheets[0].dv[0].f1, "\"Yes,No\"");

    // A later edit can require the converter after the source was opened
    // natively. Keep both original property streams and the newly authored CF.
    let with_cf = scratch.path().join("conditional.xls");
    std::fs::write(
        &with_cf,
        include_bytes!("fixtures/office-compat/gb2312-double-underline-validation-cf.xls"),
    )
    .unwrap();
    offline.sheets[0].cf = xlsx::load(&with_cf).unwrap().sheets[0].cf.clone();
    offline.sheets[0].cf_dirty = true;
    let receipt = xlsx::save_atomic_with_receipt(&offline_path, &offline).unwrap();
    receipt.apply_to(&mut offline);
    assert_eq!(properties(&offline_path), before);
    let reopened = xlsx::load(&offline_path).unwrap();
    assert_eq!(reopened.sheets[0].cf.blocks[0].ranges, [(3, 3, 3, 3)]);
    assert_eq!(reopened.sheets[0].dv[0].ranges, [(1, 1, 1, 1)]);
}

#[test]
fn whole_column_tail_many_bands_and_single_quoted_list_roundtrip_in_biff8_xls() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("extended-dv.xls");
    let mut book = Workbook::new_blank();
    let many_bands: Vec<(u32, u32, u32, u32)> = (0..500u32).map(|i| (i * 2, 2, i * 2, 2)).collect();
    book.sheets[0].dv = vec![
        DataValidation {
            ranges: vec![(0, 14, 1_048_575, 14), (11, 0, 11, 16_383)],
            kind: DvKind::List,
            f1: r#""普通常规,普通常规1""#.into(),
            ..Default::default()
        },
        DataValidation {
            ranges: vec![(12, 15, 1_048_575, 15), (0, 0, 1_048_575, 16_383)],
            kind: DvKind::List,
            f1: r#""普通常规""#.into(),
            ..Default::default()
        },
        DataValidation {
            ranges: vec![(1, 1, 5, 1)],
            kind: DvKind::List,
            f1: "普通常规(A),普通常规(B)".into(),
            ..Default::default()
        },
        DataValidation {
            ranges: many_bands.clone(),
            kind: DvKind::Custom,
            f1: "MOD(B1,2)=0".into(),
            ..Default::default()
        },
    ];

    xlsx::save_atomic(&path, &book).unwrap();
    let bytes = stream(&path);
    let dval = records(&bytes).find(|r| r.0 == 0x1b2).unwrap().1;
    let cdv = u32::from_le_bytes(dval[14..18].try_into().unwrap());
    // 1 + 1 + 1 + 2 (500 ranges split into 432 + 68) = 5 DV records.
    assert_eq!(cdv, 5);
    assert_eq!(records(&bytes).filter(|r| r.0 == 0x1be).count(), 5);

    let (reopened, diag) = xlsx::load_diag(&path).unwrap();
    assert!(!diag.has_fatal(), "{}", diag.summary());
    let rules = &reopened.sheets[0].dv;
    assert_eq!(rules.len(), 5);
    assert_eq!(rules[0].ranges, [(0, 14, 65535, 14), (11, 0, 11, 255)]);
    assert_eq!(rules[0].f1, r#""普通常规,普通常规1""#);
    assert_eq!(rules[1].ranges, [(12, 15, 65535, 15), (0, 0, 65535, 255)]);
    assert_eq!(rules[1].f1, r#""普通常规""#);
    assert_eq!(rules[2].ranges, [(1, 1, 5, 1)]);
    assert_eq!(rules[2].f1, r#""普通常规(A),普通常规(B)""#);
    let mut combined_bands = rules[3].ranges.clone();
    combined_bands.extend_from_slice(&rules[4].ranges);
    assert_eq!(combined_bands, many_bands);
    assert_eq!(rules[3].f1, "MOD(B1,2)=0");
    // Each disjoint area uses its own anchor, including the first of a new record.
    assert_eq!(rules[4].f1, "MOD(B1,2)=0");
}
