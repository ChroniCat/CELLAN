#![cfg(test)]

use crate::ai_sandbox::io_helpers::read_table_json;
use crate::ai_sandbox::{MountSpec, ReadOnlyMounts};
use crate::csv_import::CsvDlg;
use crate::sheet_edit_target::SheetEditTarget;
use crate::test_env::TestEnv;
use crate::{SheetApp, egui};
use sheetcore::Value;

// ============================================================================
// #318 — App-level CSV import dialog & AI sandbox bounded CSV reader
// ============================================================================

#[test]
fn m5p3a_318_csv_import_dialog_and_ai_sandbox_bounded_read_preserve_quoted_empty_rows() {
    let env = TestEnv::new("m5p3a-318-csv");
    let in_dir = env.path("csv_in");
    std::fs::create_dir_all(&in_dir).unwrap();

    // 1. Wizard preview + formal import write via `CsvDlg` + `SheetApp::confirm_csv`
    let dlg_cases: [(&str, &str, char, Vec<Vec<&str>>); 5] = [
        ("empty_ascii.csv", "a\n\"\"\nb", '"', vec![vec!["a"], vec![""], vec!["b"]]),
        ("empty_fw.csv", "a\n＂＂\nb", '＂', vec![vec!["a"], vec![""], vec!["b"]]),
        ("space_ascii.csv", "a\n\" \"\nb", '"', vec![vec!["a"], vec![" "], vec!["b"]]),
        ("trailing_no_lf.csv", "a\n\"\"", '"', vec![vec!["a"], vec![""]]),
        ("trailing_lf.csv", "a\n\"\"\n", '"', vec![vec!["a"], vec![""]]),
    ];

    let ctx = egui::Context::default();
    for (file_name, content, quote, expected_ref) in dlg_cases {
        let path = in_dir.join(file_name);
        std::fs::write(&path, content).unwrap();
        let expected: Vec<Vec<String>> = expected_ref
            .iter()
            .map(|r| r.iter().map(|s| (*s).to_owned()).collect())
            .collect();

        let mut app = SheetApp::new_with_context(&ctx, None);
        app.app.autosave = false;
        app.doc.collab.auto_share = false;
        let mut dlg = CsvDlg::new(&path, SheetEditTarget::current(&app, (0, 0)), &app.wb);
        if quote != '"' {
            dlg.quote = quote;
            dlg.selected_delim = Some(',');
            dlg.reload();
        }
        dlg.wait_preview();
        assert!(dlg.err.is_none(), "{file_name}: unexpected CsvDlg err: {:?}", dlg.err);
        assert_eq!(dlg.preview(), expected.as_slice(), "{file_name}: CsvDlg preview mismatch");

        app.confirm_csv(dlg);
        app.finish_csv_probe();
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::text("a"), "{file_name}: A1");
        if expected[1][0].is_empty() {
            assert_eq!(app.wb.sheet(0).value(1, 0), Value::Empty, "{file_name}: A2");
        } else {
            assert_eq!(
                app.wb.sheet(0).value(1, 0),
                Value::text(expected[1][0].as_str()),
                "{file_name}: A2"
            );
        }
        if expected.len() == 3 {
            assert_eq!(
                app.wb.sheet(0).value(2, 0),
                Value::text("b"),
                "{file_name}: A3 must remain on row 3"
            );
        }
    }

    // 2. AI sandbox bounded/paged CSV read (`read_table_json` -> `parse_csv_bounded` -> `scan_csv_bounded`).
    //    On 95dd2ed6, `trailing_no_lf.csv` (`a\n""` without trailing `\n`) drops the final quoted empty
    //    row because `scan_csv_bounded` only checks `field_nonempty || cur_cols > 0` at EOF.
    let mut mounts = ReadOnlyMounts::from_specs(&[MountSpec {
        virtual_path: "/input".into(),
        host_path: in_dir,
    }])
    .unwrap();

    let sandbox_cases: [(&str, usize, Vec<Vec<&str>>); 4] = [
        ("/input/empty_ascii.csv", 3, vec![vec!["a"], vec![""], vec!["b"]]),
        ("/input/space_ascii.csv", 3, vec![vec!["a"], vec![" "], vec!["b"]]),
        ("/input/trailing_lf.csv", 2, vec![vec!["a"], vec![""]]),
        ("/input/trailing_no_lf.csv", 2, vec![vec!["a"], vec![""]]),
    ];

    for (vpath, want_rows, want_cells) in sandbox_cases {
        let json = read_table_json(&mut mounts, vpath, None, 20, 20)
            .unwrap_or_else(|e| panic!("{vpath}: read_table_json failed: {e:?}"));
        assert_eq!(
            json["total_rows"].as_u64(),
            Some(want_rows as u64),
            "{vpath}: total_rows mismatch, full json={json}"
        );
        let got_rows: Vec<Vec<String>> = json["rows"]
            .as_array()
            .expect("rows array")
            .iter()
            .map(|r| {
                r.as_array()
                    .expect("row array")
                    .iter()
                    .map(|c| c.as_str().unwrap_or_default().to_owned())
                    .collect()
            })
            .collect();
        let expected: Vec<Vec<String>> = want_cells
            .iter()
            .map(|r| r.iter().map(|s| (*s).to_owned()).collect())
            .collect();
        assert_eq!(got_rows, expected, "{vpath}: bounded CSV rows mismatch");
    }
}
