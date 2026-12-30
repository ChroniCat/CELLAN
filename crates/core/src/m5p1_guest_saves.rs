use crate::sync::{BaselineBook, Op, Peer, ValueWire};
use crate::{Cell, Value, Workbook};

#[test]
fn m5p1_629_two_member_saves_keep_the_winning_stamp_on_each_sheet() {
    let mut wb = Workbook::new_blank();
    let number = |x| Cell { value: Value::Number(x), formula: None };
    wb.sheet_mut(0).set(0, 0, number(1.0));
    wb.sheet_mut(0).set(0, 1, number(44.0));
    let mut member = Peer::new(7);
    member.cells.set_baseline(BaselineBook::from_workbook(2, &wb));
    let edit = |sheet, col, ts, site| Op {
        sheet, row: 0, col, ts, site, value: ValueWire::Number(81.0), formula: None,
    };
    assert!(member.apply(edit(0, 0, 11, 3)));
    wb.sheet_mut(0).set(0, 0, number(81.0));
    for ts in [100, 200] {
        member.cells.compact_guest_overlay(BaselineBook::compacted_from_workbook(&wb, ts), ts);
        assert_eq!(member.cells.overlay_len(), 0);
        assert_eq!(member.cells.get(&(0,0,0)).unwrap().ts, 11);
        assert_eq!(member.cells.get(&(0,0,1)).unwrap().ts, 1);
    }
    member.duplicate_sheet(0, 0, "Copy");
    for si in [0,1] {
        assert!(!member.apply(edit(si, 0, 10, 9)));
        assert!(!member.apply(edit(si, 0, 11, 2)));
        assert!(member.apply(edit(si, 0, 11, 4)));
        assert!(member.apply(edit(si, 1, 5, 3)));
    }
}
