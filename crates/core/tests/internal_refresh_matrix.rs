//! 对照只认逐格坐标、工作表输入和绑定，完全不调用产品的矩形判定或候选规划器。
use sheetcore::{
    Cell, Sheet, Value, Workbook,
    external::{self, Kind, Source},
    structural::{Structural, apply_structural_wb},
};
use std::collections::BTreeMap;

type Size = (u32, u32);
type Point = (u32, u32);
const AT: Point = (4, 3); // D5
const FIRST: Point = (1, 1); // Report!B2

fn number(v: u32) -> Cell {
    Cell {
        value: Value::Number(f64::from(v)),
        formula: None,
    }
}

fn inputs(s: &Sheet) -> BTreeMap<Point, Cell> {
    s.iter()
        .map(|(k, v)| ((k.row, k.col), v.into_owned()))
        .collect()
}

fn cases() -> Vec<(Size, Size)> {
    let mut v = Vec::new();
    for r in 2..=4 {
        for c in 2..=4 {
            for h in (r - 1)..=(r + 1) {
                for w in (c - 1)..=(c + 1) {
                    v.push(((r, c), (h, w)));
                }
            }
        }
    }
    v.extend([
        ((2, 4), (4, 2)),
        ((4, 2), (2, 4)),
        ((2, 2), (4, 4)),
        ((4, 4), (2, 2)),
    ]);
    v
}

fn member((r, c): Point, (h, w): Size) -> bool {
    r >= AT.0 && c >= AT.1 && r - AT.0 < h && c - AT.1 < w
}

fn tile() -> impl Iterator<Item = Point> {
    (3..=9).flat_map(|r| (2..=8).map(move |c| (r, c))) // C4:I10
}

fn source_rect((h, w): Size) -> (u32, u32, u32, u32) {
    (FIRST.0, FIRST.1, FIRST.0 + h - 1, FIRST.1 + w - 1)
}

fn project((r, c): Point) -> Cell {
    let (sr, sc) = (r - AT.0 + FIRST.0, c - AT.1 + FIRST.1);
    let mut cell = number(4000 + sr * 100 + sc);
    cell.formula = Some(format!("=Report!{}", sheetcore::cell_name(sr, sc)).into());
    cell
}

fn sample(old: Size, new: Size) -> Workbook {
    let mut wb = Workbook::new_blank();
    wb.sheets.truncate(1);
    wb.sheet_mut(0).name = "Data".into();
    wb.sheets.push(Sheet::new("Report"));
    for r in 1..=old.0 {
        for c in 1..=old.1 {
            wb.sheet_mut(1).set(r, c, number(100 * r + c));
        }
    }
    let mut src = Source {
        name: "_sc_src_1".into(),
        target_sheet: Some("Data".into()),
        at: AT,
        kind: Kind::Internal {
            sheet: "Report".into(),
            rect: source_rect(old),
        },
        rows: 0,
        cols: 0,
        csv_opts: None,
    };
    (src.rows, src.cols) = external::refresh(&mut wb, 0, &src).expect("initial link");
    assert_eq!((src.rows, src.cols), old);
    wb.sources.push(src);
    // 真实结构变化，第一行、第一列固定，哪怕缩到 1×1 仍有合法来源。
    for (row, a, b) in [(true, old.0, new.0), (false, old.1, new.1)] {
        if a == b {
            continue;
        }
        let at = 2;
        let n = a.abs_diff(b);
        let op = match (row, b > a) {
            (true, true) => Structural::InsertRows { at, n },
            (true, false) => Structural::DeleteRows { at, n },
            (false, true) => Structural::InsertCols { at, n },
            (false, false) => Structural::DeleteCols { at, n },
        };
        apply_structural_wb(&mut wb, 1, &op);
    }
    let src = &wb.sources[0];
    assert_eq!(
        src.kind,
        Kind::Internal {
            sheet: "Report".into(),
            rect: source_rect(new)
        }
    );
    assert_eq!((src.at, src.rows, src.cols), (AT, old.0, old.1));
    // 让最先写的交集首格一定有实质差异。错误实现若先写首格再报告失败，也会被发现。
    for r in 1..=new.0 {
        for c in 1..=new.1 {
            wb.sheet_mut(1).set(r, c, number(4000 + 100 * r + c));
        }
    }
    for (r, c) in tile() {
        if !member((r, c), old) && !member((r, c), new) {
            wb.sheet_mut(0).set(r, c, number(8000 + 100 * r + c));
        }
    }
    assert_eq!(wb.sheet(0).formula_of(AT.0, AT.1), Some("=Report!B2"));
    assert_ne!(wb.sheet(0).value(AT.0, AT.1), project(AT).value);
    wb
}

#[test]
fn independent_membership_oracle_checks_every_cell_in_85_projection_pairs() {
    let mut count = [0usize; 5]; // 交集、增加、退出、包围框空角、外围
    let mut n = 0;
    for (old, new) in cases() {
        let mut wb = sample(old, new);
        let source = inputs(wb.sheet(1));
        let mut wanted = inputs(wb.sheet(0));
        let src = wb.sources[0].clone();
        for p in tile() {
            let idx = match (member(p, old), member(p, new)) {
                (true, true) => 0,
                (false, true) => 1,
                (true, false) => 2,
                (false, false) if member(p, (old.0.max(new.0), old.1.max(new.1))) => 3,
                _ => 4,
            };
            count[idx] += 1;
            if idx == 1 {
                assert!(!wanted.contains_key(&p));
            }
            if idx <= 1 {
                wanted.insert(p, project(p));
            } else if idx == 2 {
                assert!(wanted.remove(&p).unwrap().formula.is_some());
            }
        }
        let actual = external::refresh(&mut wb, 0, &src)
            .unwrap_or_else(|e| panic!("{old:?} -> {new:?}: {e}"));
        assert_eq!(actual, new);
        assert_eq!(inputs(wb.sheet(0)), wanted, "{old:?} -> {new:?}");
        assert_eq!(inputs(wb.sheet(1)), source);
        // 直接调用只返回尺寸。登记来源由应用层在正式采纳时负责。
        assert_eq!(wb.sources, [src]);
        n += 1;
    }
    assert_eq!((n, count), (85, [592, 173, 173, 26, 3201]));
}

#[test]
fn every_growth_and_retirement_conflict_keeps_source_and_target_unmodified() {
    let mut hits = [0usize; 2];
    for (old, new) in cases() {
        let base = sample(old, new);
        let src = base.sources[0].clone();
        for (r, c) in tile().filter(|&p| member(p, old) != member(p, new)) {
            for supplied in [
                number(999),
                Cell {
                    value: Value::Number(999.),
                    formula: Some("=900+99".into()),
                },
                Cell {
                    value: Value::Text("".into()),
                    formula: Some("=\"\"".into()),
                },
            ] {
                let mut wb = base.clone();
                wb.sheet_mut(0).set(r, c, supplied.clone());
                assert_eq!(wb.sheet(0).get(r, c).as_deref(), Some(&supplied));
                let before = wb.clone();
                let key = sheetcore::cell_name(r, c);
                let reason = external::refresh(&mut wb, 0, &src).expect_err("occupied cell");
                assert!(
                    reason.to_string().contains(key.as_str()),
                    "{old:?} -> {new:?}, {key}: {reason}"
                );
                assert_eq!(wb.sources, before.sources);
                assert_eq!(wb.dirty, before.dirty);
                assert_eq!(wb.styles.len(), before.styles.len());
                for si in 0..2 {
                    let (a, b) = (wb.sheet(si), before.sheet(si));
                    assert_eq!(
                        a.cell_version(),
                        b.cell_version(),
                        "{old:?} -> {new:?}, {key}"
                    );
                    assert_eq!(a.formula_revision(), b.formula_revision());
                    assert_eq!(inputs(a), inputs(b));
                }
                hits[usize::from(member((r, c), old))] += 1;
            }
        }
    }
    assert_eq!(hits, [519, 519]);
}
