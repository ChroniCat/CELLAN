//! 带打开密码的文件：什么时候该问密码，问不到、答错、文件坏了各怎么说。

use sheetcore::crypto::{self, EncryptionSettings, OpenDenied};
use sheetcore::{Cell, Value, Workbook, other_book, wps_data, xlsx};
use std::cell::RefCell;
use std::io::Write;
use std::path::{Path, PathBuf};

const DEFAULT: &str = "VelvetSweatshop";
const TEXT: &str = "机密内容";

fn text(value: &str) -> Cell {
    Cell { value: Value::text(value), formula: None }
}

fn write(dir: &Path, name: &str, password: Option<&str>) -> PathBuf {
    let mut wb = Workbook::new_blank();
    wb.sheet_mut(0).set(0, 0, text("项目"));
    wb.sheet_mut(0).set(1, 0, text(TEXT));
    wb.encryption = password.map(EncryptionSettings::new);
    let path = dir.join(name);
    xlsx::save_atomic(&path, &wb).unwrap();
    path
}

fn denied<T>(result: anyhow::Result<T>) -> Option<OpenDenied> {
    OpenDenied::of(&result.err().expect("应当打不开"))
}

/// 受权限管理的文件：只有密文，没有打开密码用的加密参数。
fn rights_managed(dir: &Path, name: &str, stream: &str) -> PathBuf {
    let path = dir.join(name);
    let mut cf = cfb::create(&path).unwrap();
    cf.create_stream(stream).unwrap().write_all(&[7; 4096]).unwrap();
    cf.create_stream("Workbook").unwrap().write_all(&[0; 512]).unwrap();
    cf.flush().unwrap();
    path
}

#[test]
fn office_default_password_opens_without_asking_and_survives_saves() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["agile.xlsx", "legacy.xls"] {
        let path = write(dir.path(), name, Some(DEFAULT));
        assert!(!crypto::needs_password(&path), "{name} 不该要密码");
        let (mut wb, diag) = xlsx::load_diag(&path).unwrap();
        assert!(!diag.has_fatal(), "{name}: {}", diag.summary());
        assert_eq!(wb.sheet(0).value(1, 0).display(), TEXT);
        assert!(!wb.has_open_password() && !wb.password_protected(), "{name} 不算设了密码");
        assert_eq!(wb.path.as_deref(), Some(path.as_path()));

        // 改完存回原处，换格式另存，都还能直接打开。
        wb.sheet_mut(0).set(2, 0, text("新增"));
        let copies = ["原处", "副本.xlsx", "副本.xls"].map(|n| dir.path().join(format!("{name}-{n}")));
        for target in [&path, &copies[1], &copies[2]] {
            xlsx::save_atomic(target, &wb).unwrap_or_else(|e| panic!("{}: {e:#}", target.display()));
            assert!(!crypto::needs_password(target), "{}", target.display());
            let back = xlsx::load(target).unwrap_or_else(|e| panic!("{}: {e:#}", target.display()));
            assert_eq!(back.sheet(0).value(1, 0).display(), TEXT);
            assert_eq!(back.sheet(0).value(2, 0).display(), "新增");
        }
    }
    // 旧版 Office 的标准加密同样处理。
    let plain = std::fs::read(write(dir.path(), "plain.xlsx", None)).unwrap();
    for (password, asks) in [(DEFAULT, false), ("自己的密码", true)] {
        let path = dir.path().join(format!("standard-{asks}.xlsx"));
        std::fs::write(&path, crypto::encrypt_standard_bytes(&plain, password).unwrap()).unwrap();
        assert!(crypto::is_encrypted(&path));
        assert_eq!(crypto::needs_password(&path), asks);
        assert_eq!(xlsx::load(&path).is_ok(), !asks);
        assert_eq!(xlsx::load_with_password(&path, password).unwrap().sheet(0).value(1, 0).display(), TEXT);
    }
}

#[test]
fn only_a_wrong_password_is_reported_as_a_wrong_password() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["user.xlsx", "user.xls"] {
        let path = write(dir.path(), name, Some("正确"));
        assert!(crypto::needs_password(&path) && crypto::is_encrypted(&path));
        assert_eq!(denied(xlsx::load(&path)), Some(OpenDenied::PasswordRequired), "{name}");
        assert_eq!(denied(xlsx::load_with_password(&path, "错误")), Some(OpenDenied::WrongPassword), "{name}");
        assert!(xlsx::load_with_password(&path, "正确").unwrap().has_open_password());
    }
    // 密码对、内容坏了：不能说成密码不对。
    let path = write(dir.path(), "damaged.xlsx", Some("正确"));
    let mut cf = cfb::open_rw(&path).unwrap();
    let mut package = Vec::new();
    std::io::Read::read_to_end(&mut cf.open_stream("EncryptedPackage").unwrap(), &mut package).unwrap();
    let last = package.len() - 20;
    package[last] ^= 0xFF;
    cf.create_stream("EncryptedPackage").unwrap().write_all(&package).unwrap();
    cf.flush().unwrap();
    drop(cf);
    assert!(crypto::needs_password(&path));
    assert_eq!(denied(xlsx::load_with_password(&path, "正确")), None);
    assert_eq!(denied(xlsx::load_with_password(&path, "错误")), Some(OpenDenied::WrongPassword));
}

#[test]
fn rights_managed_files_explain_themselves_and_never_ask_for_a_password() {
    let dir = tempfile::tempdir().unwrap();
    for (name, stream) in [("irm.xlsx", "EncryptedPackage"), ("irm.xls", "\u{9}DRMContent")] {
        let path = rights_managed(dir.path(), name, stream);
        assert!(!crypto::needs_password(&path), "{name} 输密码没有用");
        assert_eq!(denied(xlsx::load(&path)), Some(OpenDenied::RightsManaged), "{name}");
        assert_eq!(denied(xlsx::load_with_password(&path, "x")), Some(OpenDenied::RightsManaged), "{name}");
        let error = other_book::load(&path, &|| false, &|_, _| panic!("不该问密码")).unwrap_err();
        assert!(error.to_string().contains("权限管理"), "{error:#}");
    }
}

#[test]
fn readers_of_other_files_ask_until_the_password_is_right_or_refused() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["other.xlsx", "other.xls"] {
        let path = write(dir.path(), name, Some("正确"));
        let asked = RefCell::new(Vec::new());
        let ask = |p: &Path, wrong: bool| {
            assert_eq!(p, path);
            asked.borrow_mut().push(wrong);
            Some(if wrong { "正确" } else { "手误" }.to_owned())
        };
        let (book, _) = other_book::load_workbook(&path, &ask).unwrap();
        assert_eq!(book.sheet(0).value(1, 0).display(), TEXT);
        assert_eq!(*asked.borrow(), [false, true], "{name} 答错后要说明是密码不对");

        assert_eq!(denied(other_book::load_workbook(&path, &|_, _| None)), Some(OpenDenied::NoPassword));
        let error = other_book::load(&path, &|| false, &|_, _| None).unwrap_err();
        assert!(!error.to_string().contains("损坏"), "{error:#}");
    }
    let plain = write(dir.path(), "plain.xlsx", None);
    assert!(other_book::load_workbook(&plain, &|_, _| panic!("没有密码的文件不该问")).is_ok());
}

#[test]
fn merging_several_protected_files_asks_for_each_and_names_the_failed_one() {
    let dir = tempfile::tempdir().unwrap();
    let files = [
        write(dir.path(), "甲.xlsx", Some("a")),
        write(dir.path(), "乙.xlsx", None),
        write(dir.path(), "丙.xls", Some("c")),
    ];
    let mut current = Workbook::new_blank();
    current.sheet_mut(0).set(0, 0, text("项目"));
    current.sheet_mut(0).set(1, 0, text("本簿"));
    let ids = [current.sheet(0).identity];
    let ask = |path: &Path, _: bool| {
        Some(if path == files[0] { "a" } else { "c" }.to_owned())
    };
    let (sheet, ..) =
        wps_data::merge_workbooks_with_external_files(current.clone(), "本簿", &ids, &files, false, &ask)
            .unwrap();
    let found = sheet.iter().filter(|(_, c)| c.value.display() == TEXT).count();
    assert_eq!(found, 3, "三个文件的数据都要在");

    let refuse = |path: &Path, _: bool| (path == files[0]).then(|| "a".to_owned());
    let error =
        wps_data::merge_workbooks_with_external_files(current, "本簿", &ids, &files, false, &refuse)
            .err()
            .unwrap();
    assert!(format!("{error:#}").contains("丙.xls"), "{error:#}");
}
