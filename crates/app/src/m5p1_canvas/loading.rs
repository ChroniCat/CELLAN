#![cfg(test)]
//! 工作簿载入期间的键盘输入。

use super::*;

const LAST: u32 = 48_000;

/// 96,001 个单元格：A1 是 7，A 列依次编号，B 列是公式。
fn big_book(env: &TestEnv) -> PathBuf {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    sh.set(0, 0, num(7.0));
    for r in 1..=LAST {
        sh.set(r, 0, num(f64::from(r)));
        let doubled = Cell {
            value: Value::Number(f64::from(r) * 2.0),
            formula: Some(format!("=A{}*2", r + 1).into()),
        };
        sh.set(r, 1, doubled);
    }
    let path = env.path("busy.xlsx");
    xlsx::save_atomic(&path, &wb).unwrap();
    path
}

fn a1(t: &Ui) -> Value {
    t.a.wb.sheet(0).value(0, 0)
}

fn type_number(t: &mut Ui, n: u8) {
    let key = [Key::Num0, Key::Num1, Key::Num2, Key::Num3, Key::Num4, Key::Num5, Key::Num6, Key::Num7, Key::Num8, Key::Num9]
        [usize::from(n)];
    t.key(key, Modifiers::NONE, Some(&n.to_string()));
    t.key(Key::Enter, Modifiers::NONE, None);
}

#[test]
fn m5p1_1161_input_during_loading_leaves_no_history_in_the_loaded_workbook() {
    let env = TestEnv::new("m5p1-1161");
    env.sc("SC_AUTO_SHARE", "0");
    let source = big_book(&env);
    for (tag, other_tab, typed) in [
        ("same", false, &[7u8][..]),
        ("different", false, &[9]),
        ("two", false, &[7, 1]),
        ("tab", true, &[7]),
        ("none", false, &[]),
    ] {
        let path = env.path(&format!("{tag}.xlsx"));
        std::fs::copy(&source, &path).unwrap();
        let mut t = if other_tab {
            let mut t = Ui::with(|_| {});
            t.select((0, 0), (0, 0));
            type_number(&mut t, 5);
            assert_eq!(t.a.undo.depth().0, 1);
            t
        } else {
            let mut t = Ui::new();
            t.idle(3);
            t
        };
        t.raw(Vec::new(), Modifiers::NONE, Some(&path));
        t.idle(1);
        assert!(t.a.tasks.open_rx.is_some(), "{tag}: the file is still loading");
        for &n in typed {
            type_number(&mut t, n);
        }
        if !typed.is_empty() {
            // 删除键同样不能改占位表。
            t.key(Key::Delete, Modifiers::NONE, None);
        }
        t.settle(&path);
        assert_eq!(a1(&t), Value::Number(7.0), "{tag}");
        assert_eq!(t.a.undo.depth(), (0, 0), "{tag}: {}", t.a.status);
        assert!(!t.a.wb.dirty && t.a.editing.is_none(), "{tag}");
        for _ in 0..3 {
            t.key(Key::Z, CTRL, None);
        }
        for (r, want) in [(0, 7.0), (1, 1.0), (2, 2.0)] {
            assert_eq!(t.a.wb.sheet(0).value(r, 0), Value::Number(want), "{tag} row {r}");
        }
        t.a.save(false);
        t.settle(&path);
        let disk = xlsx::load(&path).unwrap();
        assert_eq!((disk.sheet(0).value(0, 0), disk.sheet(0).value(1, 0)), (Value::Number(7.0), Value::Number(1.0)), "{tag}");
        // 载入以后照常输入、撤销、重做。
        t.select((0, 0), (0, 0));
        type_number(&mut t, 5);
        assert_eq!((a1(&t), t.a.undo.depth()), (Value::Number(5.0), (1, 0)), "{tag}");
        t.key(Key::Z, CTRL, None);
        assert_eq!((a1(&t), t.a.undo.depth()), (Value::Number(7.0), (0, 1)), "{tag}");
        t.key(Key::Y, CTRL, None);
        assert_eq!(a1(&t), Value::Number(5.0), "{tag}");
        if other_tab {
            // 原标签自己的历史没有丢。
            t.a.switch_tab(0);
            t.idle(2);
            assert_eq!((a1(&t), t.a.undo.depth()), (Value::Number(5.0), (1, 0)));
            t.key(Key::Z, CTRL, None);
            assert_eq!(a1(&t), Value::Empty);
        }
    }
}
