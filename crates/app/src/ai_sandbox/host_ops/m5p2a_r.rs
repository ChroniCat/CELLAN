#![cfg(test)]

use super::*;
use crate::ai_sandbox::fs_guard::mount_specs_from_paths;
use std::{
    fs,
    path::{Path, PathBuf},
};
fn mount(w: &Workbook, input: &[PathBuf], out: Option<&Path>) -> WorkbookBridge {
    let out = out.map(|p| {
        fs::create_dir_all(p).unwrap();
        OutputDirSpec::new(p.to_path_buf())
    });
    WorkbookBridge::from_workbook(w, 0, &mount_specs_from_paths(input), out).unwrap()
}
fn qv_invoke(
    b: &mut WorkbookBridge,
    name: &str,
    args: Vec<JsonValue>,
    kw: Vec<(&str, JsonValue)>,
) -> JsonValue {
    let r = b.handle_call(HostRequest {
        name: name.into(),
        args,
        kwargs: kw.into_iter().map(|(k, v)| (k.into(), v)).collect(),
    });
    match r {
        HostResponse::Ok { value } => value,
        HostResponse::RangeData(d) => d.into_json(),
        HostResponse::Err { exc_type, .. } => {
            println!("call={name} refused={exc_type:?}");
            JsonValue::Null
        }
    }
}
fn qv_text(s: &str) -> Cell {
    Cell {
        formula: None,
        value: Value::text(s),
    }
}
#[test]
fn m5p2a_890_missing_attachment_marks_listing_incomplete() {
    let env = crate::test_env::TestEnv::new("qv-biz-missing");
    let p = env.path("one.csv");
    let q = env.path("two.csv");
    let files = [p, q.clone()];
    for f in &files {
        fs::write(f, "x,y\n1,2\n").unwrap();
    }
    let mut b = mount(&Workbook::new_blank(), &files, None);
    for case in ["both", "gone"] {
        if case == "gone" {
            fs::rename(&q, env.path("moved.csv")).unwrap();
        }
        let v = qv_invoke(&mut b, "list_files_page", vec![json!("/files")], vec![]);
        assert_eq!(
            v["entries"].as_array().unwrap().len(),
            if case == "gone" { 1 } else { 2 }
        );
        assert_eq!(v["truncated"], case == "gone");
        if case == "gone" {
            assert!(v["warning"].is_string() || b.list_files_warning().is_some());
        }
    }
}
#[test]
fn m5p2a_885_oversized_reply_is_not_a_verified_read() {
    let env = crate::test_env::TestEnv::new("qv-biz-ipc");
    let root = env.path("input");
    fs::create_dir_all(&root).unwrap();
    for (tag, count) in [("missing", 0), ("small", 4), ("full", 4300)] {
        let path = root.join(format!("{tag}.xlsx"));
        let vp = format!("/input/{tag}.xlsx");
        let mut w = Workbook::new_blank();
        let x = qv_text(&"X".repeat(8192));
        for r in 0..count {
            w.sheet_mut(0).set(r, 0, x.clone());
        }
        if count > 0 {
            sheetcore::xlsx::save_atomic(&path, &w).unwrap();
        }
        let mut b = mount(&Workbook::new_blank(), &[root.clone()], None);
        let answer = b.handle_call(HostRequest {
            name: "read_table".into(),
            args: vec![json!(vp), json!(null), json!(5000), json!(1)],
            kwargs: Default::default(),
        });
        let host_ok = matches!(answer, HostResponse::Ok { .. });
        let mut wire = Vec::new();
        crate::ai_sandbox::send_host_reply(&mut wire, 1, answer, &b.mounts).unwrap();
        let oversize = String::from_utf8_lossy(&wire).contains("exceeded sandbox IPC frame limit");
        let v = qv_invoke(
            &mut b,
            "verify_files",
            vec![json!([vp]), json!("reads")],
            vec![],
        );
        assert_eq!(
            v["matched"],
            tag == "small",
            "{tag} host={host_ok} oversized={oversize}"
        );
        assert_eq!(v["missing_count"], usize::from(tag != "small"));
    }
}
fn csv(p: &Path, id: &str, amount: u32) {
    fs::write(p, format!("\u{feff}订单号,金额\n{id},{amount}\n")).unwrap();
}
fn report(b: &mut WorkbookBridge, file: &str) -> JsonValue {
    qv_invoke(
        b,
        "combine_tables",
        vec![json!({"folder":"/input"}), json!(file)],
        vec![("verify_all", json!(true))],
    )
}
fn data(out: &Path, file: &str, i: u32) -> String {
    sheetcore::xlsx::load(&out.join(file))
        .ok()
        .and_then(|w| w.sheet(0).get(i, 3).map(|c| c.value.display()))
        .unwrap_or_default()
}
#[test]
fn m5p2a_888_renaming_does_not_repeat_identical_report() {
    let env = crate::test_env::TestEnv::new("qv-biz-report");
    let root = env.path("input");
    let out = env.path("out");
    fs::create_dir_all(&root).unwrap();
    csv(&root.join("a.csv"), "A", 10);
    csv(&root.join("b.csv"), "B", 20);
    let mut b = mount(&Workbook::new_blank(), &[root.clone()], Some(&out));
    for (tag, n) in [
        ("first", "one.xlsx"),
        ("same", "one.xlsx"),
        ("renamed", "two.xlsx"),
        ("changed", "three.xlsx"),
    ] {
        if tag == "changed" {
            csv(&root.join("a.csv"), "A", 30);
        }
        let v = report(&mut b, n);
        if matches!(tag, "same" | "renamed") {
            assert!(v.is_null(), "{tag}");
            assert!(!out.join("two.xlsx").exists());
        } else {
            assert!(!v.is_null());
            assert_eq!(data(&out, n, 1), if tag == "first" { "10" } else { "30" });
        }
    }
}
fn local(root: &Path) -> WorkbookBridge {
    WorkbookBridge::from_workbook(
        &Workbook::new_blank(),
        0,
        &mount_specs_from_paths(&[root.to_owned()]),
        None,
    )
    .unwrap()
}
fn get(b: &mut WorkbookBridge, name: &str, args: Vec<JsonValue>) -> HostResponse {
    b.handle_call(HostRequest {
        name: name.to_owned(),
        args,
        kwargs: Default::default(),
    })
}
#[test]
fn m5p2a_914_table_preview_coordinates_match_source() {
    let env = crate::test_env::TestEnv::new("qcpagesindorigin");
    let root = env.path("sheet");
    fs::create_dir_all(&root).unwrap();
    let mut wb = Workbook::new_blank();
    let s = wb.sheet_mut(0);
    for (r, c, t) in [(8, 4, "订单号"), (8, 5, "金额"), (9, 4, "2025-01")] {
        s.set(r, c, sheetcore::wps_data::text_cell(t));
    }
    s.set(
        9,
        5,
        sheetcore::Cell {
            value: sheetcore::Value::Number(88.),
            formula: None,
        },
    );
    sheetcore::xlsx::save_atomic(&root.join("b.xlsx"), &wb).unwrap();
    let mut b = local(&root);
    let file = "/input/b.xlsx";
    for (rows, cols) in [(8, 4), (8, 6), (10, 4), (10, 6)] {
        let HostResponse::Ok { value } = get(
            &mut b,
            "read_table",
            vec![json!(file), json!(null), json!(rows), json!(cols)],
        ) else {
            panic!("read")
        };
        let r = value["rows"]
            .as_array()
            .unwrap()
            .iter()
            .position(|row| row.as_array().unwrap().iter().any(|v| v == "订单号"))
            .unwrap();
        let c = value["rows"][r]
            .as_array()
            .unwrap()
            .iter()
            .position(|v| v == "订单号")
            .unwrap();
        assert_eq!(value["start_row"].as_u64().unwrap_or(0) + r as u64, 9);
        assert_eq!(value["start_col"].as_u64().unwrap_or(0) + c as u64, 5);
    }
}

#[test]
fn m5p2a_885_table_verification_requires_complete_pages_from_one_source() {
    let env = crate::test_env::TestEnv::new("complete-pages");
    let root = env.path("input");
    fs::create_dir_all(&root).unwrap();
    let csv = root.join("part.csv");
    let source = |id: u32| fs::write(&csv, format!("x,y\n{id},2\n3,4\n")).unwrap();
    source(1);
    let mut b = mount(&Workbook::new_blank(), &[root], None);
    let file = "/input/part.csv";
    let page = |b: &mut WorkbookBridge, r: u32, c: u32| {
        let result = qv_invoke(
            b,
            "read_table",
            vec![
                json!(file),
                json!(null),
                json!(2),
                json!(1),
                json!(r),
                json!(c),
            ],
            vec![],
        );
        assert_eq!(result["truncated"], true);
        qv_invoke(
            b,
            "verify_files",
            vec![json!([file]), json!("reads")],
            vec![],
        )["matched"]
            .as_bool()
            .unwrap()
    };
    assert!(!page(&mut b, 2, 1));
    assert!(!page(&mut b, 0, 0));
    source(5);
    assert!(!page(&mut b, 2, 0));
    assert!(!page(&mut b, 0, 1));
    assert!(!page(&mut b, 2, 1));
    for (r, c) in [(0, 0), (2, 0), (0, 1)] {
        assert!(!page(&mut b, r, c));
    }
    assert!(page(&mut b, 2, 1));
}
