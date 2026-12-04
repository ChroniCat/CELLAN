use sheetcore::{
    crypto, fixups,
    model::{Cell, Sheet, Value, Workbook},
    patch,
    sort_filter::{ColorFilter, Filter},
    style::CellStyle,
    table::{self, Table},
    xlsx,
};
use std::path::Path;

fn text(sh: &mut Sheet, row: u32, col: u32, value: &str) {
    sh.set(
        row,
        col,
        Cell {
            value: Value::Text(value.into()),
            formula: None,
        },
    );
}

fn refresh(wb: &mut Workbook) {
    let sh = &mut wb.sheets[0];
    sh.hidden_rows = sh.filtered_rows(&wb.styles, wb.date_system);
    sh.filter_dirty = true;
}

fn workbook(count: u32, stacked: bool, ordinary: bool) -> Workbook {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    for i in 0..count {
        let (r, c) = if stacked { (i * 7, 0) } else { (0, i * 3) };
        let totals = i % 2 == 1;
        let mut f = Filter::new(r, c, r + 4, c + 1);
        let keep = format!("保留{i}");
        f.allows.insert(c, [keep.clone()].into_iter().collect());
        text(sh, r, c, "地区");
        text(sh, r, c + 1, "备注");
        for offset in 1..=4 {
            text(
                sh,
                r + offset,
                c,
                if offset == i % 3 + 1 { "隐藏" } else { &keep },
            );
            text(sh, r + offset, c + 1, "正文");
        }
        if totals {
            text(sh, r + 5, c, "总计");
        }
        sh.tables.push(Table {
            name: format!("Orders_{i}"),
            display: format!("Orders_{i}"),
            range: (r, c, r + 4 + u32::from(totals), c + 1),
            columns: vec!["地区".into(), "备注".into()],
            totals_row: totals,
            filter: Some(Box::new(f)),
            ..Default::default()
        });
    }
    if ordinary {
        text(sh, 75, 0, "审核");
        text(sh, 76, 0, "通过");
        text(sh, 77, 0, "退回");
        let mut f = Filter::new(75, 0, 77, 0);
        f.allows
            .insert(0, ["通过".to_owned()].into_iter().collect());
        sh.filter = Some(f);
    }
    sh.tables_dirty = true;
    sh.hidden_rows_user = [1, 80].into_iter().collect();
    text(sh, 80, 0, "手动隐藏");
    refresh(&mut wb);
    wb
}

fn check(expected: &Workbook, actual: &Workbook) {
    let sh = expected.sheet(0);
    let back = actual.sheet(0);
    assert_eq!(back.tables.len(), sh.tables.len());
    assert_eq!(back.filter, sh.filter, "worksheet filter");
    assert_eq!(back.filters().count(), sh.filters().count());
    for t in &sh.tables {
        let other = back.tables.iter().find(|b| b.name == t.name).unwrap();
        assert_eq!(other.filter_range(), t.filter_range());
        assert_eq!(other.filter, t.filter, "{}", t.name);
    }
    assert_eq!(back.hidden_rows.intervals(), sh.hidden_rows.intervals());
    assert_eq!(
        back.hidden_rows_user.intervals(),
        sh.hidden_rows_user.intervals()
    );
}

fn worksheet_filters(path: &Path) -> Vec<String> {
    let bytes = fixups::read_part_file(path, "xl/worksheets/sheet1.xml").unwrap();
    let doc = roxmltree::Document::parse(std::str::from_utf8(&bytes).unwrap()).unwrap();
    doc.root_element()
        .children()
        .filter(|n| n.has_tag_name("autoFilter"))
        .map(|n| n.attribute("ref").unwrap().to_owned())
        .collect()
}

#[test]
fn implicit_table_range_uses_relative_columns_and_excludes_totals() {
    let xml = r#"<x:table xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main"
        name="Sales" displayName="Sales" ref="D3:E10" totalsRowCount="1">
        <x:autoFilter><x:filterColumn colId="1"><x:filters><x:filter val="华东"/></x:filters>
        </x:filterColumn>
        <x:filterColumn colId="2"><x:filters><x:filter val="旧列"/></x:filters></x:filterColumn>
        <x:filterColumn><x:filters><x:filter val="无列号"/></x:filters></x:filterColumn>
        </x:autoFilter>
        <x:tableColumns count="2"><x:tableColumn id="1" name="订单"/>
        <x:tableColumn id="2" name="地区"/></x:tableColumns></x:table>"#;
    let mut t = table::parse_table_xml(xml).unwrap();
    let f = t.filter.as_deref().unwrap();
    assert_eq!(f.range, (2, 3, 8, 4));
    assert_eq!(f.allows.len(), 1, "{f:?}");
    assert_eq!(f.allows[&4], ["华东".to_owned()].into_iter().collect());
    assert_eq!(
        table::parse_table_xml(&table::table_xml(&t, 1))
            .unwrap()
            .filter,
        t.filter
    );
    t.header_row = false;
    let xml = table::table_xml(&t, 1);
    assert!(!xml.contains("autoFilter"));
    assert!(!table::parse_table_xml(&xml).unwrap().header_row);
}

#[test]
fn new_default_arrows_are_not_recreated_after_explicit_close() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("default-arrows.xlsx");
    let mut wb = workbook(2, true, false);
    let sh = wb.sheet_mut(0);
    for t in &mut sh.tables {
        t.filter = None;
    }
    sh.filter_dirty = false;
    sh.hidden_rows.clear();
    xlsx::save_atomic(&path, &wb).unwrap();
    let mut back = xlsx::load(&path).unwrap();
    assert_eq!(back.sheet(0).filters().count(), 2);
    assert!(back.sheet(0).filters().all(|f| !f.has_any_active()));
    back.sheet_mut(0).tables[0].filter = None;
    refresh(&mut back);
    xlsx::save_atomic(&path, &back).unwrap();
    let mut reloaded = xlsx::load(&path).unwrap();
    check(&back, &reloaded);
    reloaded.sheet_mut(0).tables_dirty = true;
    xlsx::save_atomic(&path, &reloaded).unwrap();
    check(&reloaded, &xlsx::load(&path).unwrap());
}

#[test]
fn two_five_and_ten_tables_roundtrip_side_by_side_and_stacked() {
    let dir = tempfile::tempdir().unwrap();
    for count in [2, 5, 10] {
        for stacked in [false, true] {
            let path = dir.path().join(format!("tables-{count}-{stacked}.xlsx"));
            let wb = workbook(count, stacked, true);
            assert!(wb.sheet(0).hidden_rows.contains(&1));
            assert!(wb.sheet(0).hidden_rows.contains(&77));
            assert!(
                wb.sheet(0)
                    .hidden_rows
                    .contains(&(if stacked { 9 } else { 2 }))
            );
            xlsx::save_atomic(&path, &wb).unwrap();
            let mut edited = xlsx::load(&path).unwrap();
            check(&wb, &edited);
            assert_eq!(worksheet_filters(&path), ["A76:A78"]);

            // Disable one ListObject and clear just the criteria of the next one.
            let sh = edited.sheet_mut(0);
            sh.tables[0].filter = None;
            let other = sh.tables[1].filter.as_deref_mut().unwrap();
            other.clear_col_all(other.range.1);
            text(sh, 76, 1, "增量编辑");
            refresh(&mut edited);
            let saved = xlsx::save_atomic_with_receipt(&path, &edited).unwrap();
            assert!(saved.used_cell_delta);
            let mut rebuilt = xlsx::load(&path).unwrap();
            check(&edited, &rebuilt);

            // Regenerate the parts with filter_dirty=false. Closed arrows stay closed.
            let sh = rebuilt.sheet_mut(0);
            sh.tables[1].style_name = "TableStyleMedium7".into();
            sh.tables_dirty = true;
            xlsx::save_atomic(&path, &rebuilt).unwrap();
            let mut back = xlsx::load(&path).unwrap();
            check(&rebuilt, &back);
            back.sheet_mut(0).filter = None;
            refresh(&mut back);
            xlsx::save_atomic(&path, &back).unwrap();
            assert!(worksheet_filters(&path).is_empty());
            check(&back, &xlsx::load(&path).unwrap());
        }
    }
}

#[test]
fn shared_dxfs_resolve_distinct_table_and_worksheet_colors_on_every_save() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("colors.xlsx");
    let mut wb = workbook(2, false, true);
    for i in 0..3 {
        let rgb = [[210, 30, 40], [10, 110, 240], [50, 180, 60]][i];
        let id = wb.styles.intern(CellStyle {
            fill: Some(rgb),
            ..Default::default()
        });
        let sh = wb.sheet_mut(0);
        let f = if i == 2 {
            sh.filter.as_mut().unwrap()
        } else {
            sh.tables[i].filter.as_deref_mut().unwrap()
        };
        let (r, c, _, _) = f.range;
        f.clear_col_all(c);
        let mut colors = vec![ColorFilter::Fill(Some(rgb))];
        if i == 1 {
            colors.push(ColorFilter::Fill(Some([10, 30, 150])));
        }
        f.set_col_colors(c, colors);
        sh.set_style(r + 1, c, id);
    }
    refresh(&mut wb);
    xlsx::save_atomic(&path, &wb).unwrap();
    let mut back = xlsx::load(&path).unwrap();
    check(&wb, &back);
    let tables = table::load(&path);
    assert_eq!(
        tables[&back.sheet(0).name][1].filter,
        wb.sheet(0).tables[1].filter
    );
    let f = back.sheet_mut(0).tables[0].filter.as_deref_mut().unwrap();
    f.set_col_colors(0, vec![ColorFilter::Font([120, 60, 20])]);
    refresh(&mut back);
    xlsx::save_atomic(&path, &back).unwrap();
    let mut rebuilt = xlsx::load(&path).unwrap();
    check(&back, &rebuilt);
    rebuilt.sheet_mut(0).tables_dirty = true;
    xlsx::save_atomic(&path, &rebuilt).unwrap();
    check(&rebuilt, &xlsx::load(&path).unwrap());
}

#[test]
fn copied_sheet_with_duplicate_table_names_targets_only_its_own_parts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("copied.xlsx");
    let mut wb = workbook(2, false, false);
    let mut copy = workbook(2, false, false).sheets.remove(0);
    copy.name = "Copy".into();
    let f = copy.tables[0].filter.as_deref_mut().unwrap();
    f.clear_col_all(0);
    f.set_col_colors(0, vec![ColorFilter::Fill(Some([10, 80, 30]))]);
    copy.tables[1].filter = None;
    copy.hidden_rows = copy.filtered_rows(&wb.styles, wb.date_system);
    wb.sheets.push(copy);
    xlsx::save_atomic(&path, &wb).unwrap();
    let mut back = xlsx::load(&path).unwrap();
    check(&wb, &back);
    for (actual, expected) in back.sheet(1).tables.iter().zip(&wb.sheet(1).tables) {
        assert_eq!(actual.filter, expected.filter);
    }

    // Editing only the copy used to patch both parts by their shared name.
    let copy = back.sheet_mut(1);
    copy.tables[0].filter = None;
    copy.hidden_rows.clear();
    copy.filter_dirty = true;
    xlsx::save_atomic(&path, &back).unwrap();
    let saved = xlsx::load(&path).unwrap();
    check(&wb, &saved);
    assert_eq!(saved.sheet(1).filters().count(), 0);
}

#[test]
fn unchanged_table_retains_its_dxf_when_another_sheet_changes_color_without_reopening() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("two-sheets.xlsx");
    let mut wb = workbook(2, false, false);
    let mut second = workbook(2, false, false).sheets.remove(0);
    second.name = "Second".into();
    for t in &mut second.tables {
        t.name.push_str("_other");
        t.display = t.name.clone();
    }
    wb.sheets.push(second);
    for (sh, rgb) in wb.sheets.iter_mut().zip([[60, 90, 200], [180, 30, 10]]) {
        let f = sh.tables[0].filter.as_deref_mut().unwrap();
        f.clear_col_all(0);
        f.set_col_colors(0, vec![ColorFilter::Fill(Some(rgb))]);
        sh.hidden_rows = sh.filtered_rows(&wb.styles, wb.date_system);
    }
    xlsx::save_atomic_with_receipt(&path, &wb)
        .unwrap()
        .adopt_document(&mut wb, &path, true);
    for sh in &mut wb.sheets {
        sh.tables_dirty = false;
        sh.filter_dirty = false;
    }
    let changed = &mut wb.sheets[1];
    changed.tables[0]
        .filter
        .as_deref_mut()
        .unwrap()
        .set_col_colors(0, vec![ColorFilter::Fill(Some([20, 120, 20]))]);
    changed.filter_dirty = true;
    xlsx::save_atomic(&path, &wb).unwrap();
    let back = xlsx::load(&path).unwrap();
    for (expected, actual) in wb.sheets.iter().zip(&back.sheets) {
        assert_eq!(
            actual.tables[0].filter, expected.tables[0].filter,
            "{}",
            expected.name
        );
    }
}

#[test]
fn imported_hidden_rows_and_encrypted_tables_use_all_filters() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("import.xlsx");
    let mut wb = workbook(5, true, false);
    wb.sheet_mut(0).hidden_rows_user = [80].into_iter().collect();
    wb.sheet_mut(0).tables[2]
        .filter
        .as_mut()
        .unwrap()
        .allows
        .insert(0, Default::default());
    refresh(&mut wb);
    xlsx::save_atomic(&path, &wb).unwrap();
    assert!(worksheet_filters(&path).is_empty());
    // Simulate an Excel-authored book with only the shared row hidden bits.
    patch::write_manual_hidden_intervals(&path, &Default::default()).unwrap();
    assert!(patch::read_manual_hidden(&path).is_none());
    check(&wb, &xlsx::load(&path).unwrap());
    let encrypted = dir.path().join("encrypted.xlsx");
    crypto::encrypt(
        &encrypted,
        &std::fs::read(&path).unwrap(),
        &crypto::EncryptionSettings::new("example"),
    )
    .unwrap();
    check(
        &wb,
        &xlsx::load_with_password(&encrypted, "example").unwrap(),
    );
}

#[test]
fn structural_edits_remap_criteria_and_recompute_remaining_exclusions() {
    use sheetcore::structural::{Structural, apply_structural_wb, move_cols_wb};
    let mut wb = workbook(2, false, true);
    let manual = wb.sheet(0).hidden_rows_user.clone();
    let ordinary = wb.sheet(0).filter.clone();
    apply_structural_wb(&mut wb, 0, &Structural::InsertCols { at: 1, n: 1 });
    let sh = wb.sheet(0);
    assert_eq!(sh.filter_at(0, 2).unwrap().range, (0, 0, 4, 2));
    assert!(sh.filter_at(0, 5).unwrap().allows.contains_key(&4));
    move_cols_wb(&mut wb, 0, 4, 1, 6);
    let sh = wb.sheet(0);
    assert!(sh.filter_at(0, 4).unwrap().allows.contains_key(&5));
    assert!(sh.hidden_rows.contains(&1) && sh.hidden_rows.contains(&2));
    apply_structural_wb(&mut wb, 0, &Structural::DeleteCols { at: 5, n: 1 });
    let sh = wb.sheet(0);
    assert!(!sh.filter_at(0, 4).unwrap().has_any_active());
    assert!(sh.hidden_rows.contains(&1) && !sh.hidden_rows.contains(&2));
    assert!(sh.hidden_rows.contains(&77));
    assert_eq!(sh.filter, ordinary);
    assert_eq!(sh.hidden_rows_user, manual);
    assert!(table::convert_table_to_range(&mut wb, "Orders_0"));
    let sh = wb.sheet(0);
    assert_eq!(sh.filters().count(), 2);
    assert!(!sh.hidden_rows.contains(&1));
    assert!(sh.hidden_rows.contains(&77));
    assert_eq!(sh.hidden_rows_user, manual);
}

#[test]
fn legacy_table_extends_at_data_boundary_even_with_totals() {
    use sheetcore::structural::{Structural, apply_structural_wb};
    for totals in [false, true] {
        let mut wb = workbook(1, false, false);
        let sh = wb.sheet_mut(0);
        let t = &mut sh.tables[0];
        t.totals_row = totals;
        t.range.2 += u32::from(totals);
        sh.filter = t.filter.take().map(|f| *f);
        apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 5, n: 1 });
        let sh = wb.sheet(0);
        let range = sh.tables[0].filter_range().unwrap();
        assert_eq!(range, (0, 0, 5, 1));
        assert_eq!(sh.filters().count(), 1);
        assert!(sh.filter_for_range(range).unwrap().allows.contains_key(&0));
        assert!(sh.hidden_rows.contains(&5));
        assert!(!sh.hidden_rows.contains(&6));
        apply_structural_wb(&mut wb, 0, &Structural::DeleteRows { at: 5, n: 1 });
        assert_eq!(wb.sheet(0).filter_at(0, 0).unwrap().range, (0, 0, 4, 1));
        assert!(!wb.sheet(0).hidden_rows.contains(&5));
    }
}
