#![cfg(test)]
use super::*;

fn run_csv(
    folder: &Path,
    collision: CollisionPolicy,
    cancel: Option<bool>,
    late: bool,
) -> BatchResult {
    let input = folder.join("src.xlsx");
    let mut w = Workbook::new_blank();
    w.sheets[0].name = "First".into();
    w.sheets.push(Sheet::new("Second"));
    for sh in &mut w.sheets {
        sh.set(0, 0, text_cell("ok"));
    }
    crate::xlsx::save_atomic(&input, &w).unwrap();
    let input = ConvertInput::from_path(input, PathBuf::new());
    let opts = ConvertOptions {
        format: ConvertFormat::Csv,
        output_dir: folder.join("out"),
        csv_scope: CsvSheetScope::AllVisibleSheets,
        collision,
        ..Default::default()
    };
    let ctl = std::sync::Arc::new(ConvertControl::new(1));
    #[cfg(windows)]
    if let Some(locked) = cancel {
        use std::os::windows::fs::OpenOptionsExt;
        let control = ctl.clone();
        let mut held = None;
        TEST_AFTER_CSV_PUBLISH.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |count, dest, _| {
                if count != 1 {
                    return;
                }
                if locked {
                    held = Some(
                        std::fs::OpenOptions::new()
                            .read(true)
                            .share_mode(1)
                            .open(dest)
                            .unwrap(),
                    );
                    assert!(held.is_some());
                }
                control.cancel();
            }))
        });
    }
    if late {
        let second = folder.join("out").join("src_Second.csv");
        TEST_AFTER_CSV_PUBLISH.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |count, _, _| {
                if count == 1 {
                    std::fs::write(&second, b"appeared after staging").unwrap();
                }
            }))
        });
    }
    let r = run_batch(&[input], &opts, &ctl, &|_, _| None, None);
    TEST_AFTER_CSV_PUBLISH.with(|h| *h.borrow_mut() = None);
    r.unwrap()
}

#[cfg(windows)]
#[test]
fn m5p2c_1344_cancelled_export_retains_rollback_receipt_if_busy() {
    for locked in [false, true] {
        let t = tempfile::tempdir().unwrap();
        let f = t.path().join("out");
        std::fs::create_dir(&f).unwrap();
        let result = run_csv(t.path(), CollisionPolicy::AutoRename, Some(locked), false);
        assert!(result.summary.cancelled);
        let (sh, _) = build_report_sheet(&result);
        let note = sh.value(1, 6).display();
        assert_eq!(f.join("src_First.csv").exists(), locked);
        assert!(!f.join("src_Second.csv").exists());
        assert_eq!(note.contains("src_First.csv"), locked, "{note}");
        assert_eq!(note.contains("未能撤回"), locked, "{note}");
    }
}

#[test]
fn m5p2c_1345_csv_partial_skip_lists_only_the_untouched_files() {
    for existing in 0..=2 {
        let t = tempfile::tempdir().unwrap();
        let f = t.path().join("out");
        std::fs::create_dir(&f).unwrap();
        let first = f.join("src_First.csv");
        let second = f.join("src_Second.csv");
        if existing > 0 {
            std::fs::write(&first, b"old").unwrap();
        }
        if existing == 2 {
            std::fs::write(&second, b"older").unwrap();
        }
        let result = run_csv(t.path(), CollisionPolicy::SkipExisting, None, false);
        let (sh, _) = build_report_sheet(&result);
        let note = sh.value(1, 6).display();
        assert_eq!(result.summary.output_files as usize, 2 - existing);
        assert_eq!(std::fs::read(&first).unwrap() == b"old", existing > 0);
        assert_eq!(std::fs::read(&second).unwrap() == b"older", existing == 2);
        assert_eq!(note.contains("src_First.csv"), existing > 0, "{note}");
        assert_eq!(note.contains("src_Second.csv"), existing == 2, "{note}");
        assert_eq!(result.summary.partial(), usize::from(existing == 1));
        assert_eq!(result.summary.succeeded, usize::from(existing == 0));
        assert_eq!(result.summary.skipped, usize::from(existing == 2));
        assert_eq!(
            sh.value(2, 3).display().contains("部分完成 1"),
            existing == 1
        );
        if existing == 1 {
            assert!(sh.value(1, 3).display().contains("部分"));
            assert!(sh.value(1, 4).display().contains("src_Second.csv"));
        }
    }
}

#[test]
fn m5p2c_1345_collision_after_staging_lists_skipped_second_sheet() {
    let t = tempfile::tempdir().unwrap();
    let f = t.path().join("out");
    std::fs::create_dir(&f).unwrap();
    let result = run_csv(t.path(), CollisionPolicy::SkipExisting, None, true);
    assert_eq!(result.summary.output_files, 1);
    assert_eq!(
        std::fs::read(f.join("src_Second.csv")).unwrap(),
        b"appeared after staging"
    );
    let (sh, _) = build_report_sheet(&result);
    assert!(sh.value(1, 3).display().contains("部分"));
    assert!(sh.value(1, 4).display().contains("src_First.csv"));
    assert!(sh.value(1, 6).display().contains("src_Second.csv"));
    assert!(!sh.value(1, 6).display().contains("src_First.csv"));
}
