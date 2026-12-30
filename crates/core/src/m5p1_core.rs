//! A saved or converted workbook must keep the numbers and the rows the original showed.
use crate::formula::m5p1::{formula, num, reopen, text};
use crate::formula::{recalc_all, recalc_all_force};
use crate::model::DateSystem;
use crate::sheet_split::{self, SplitControl};
use crate::sort_filter::Filter;
use crate::style::CellStyle;
use crate::table_sync::TableIntent;
use crate::tx::{TxIntent, WorkbookTx};
use crate::undo::UndoStack;
use crate::xlinks::{self, ExternalBook};
use crate::{Sheet, Value, Workbook, xlsx};
use std::path::Path;

fn fill(sh: &mut Sheet, rows: &[&[&str]]) {
    for (r, row) in rows.iter().enumerate() {
        for (c, s) in row.iter().enumerate() {
            let cell = match s.parse::<f64>() {
                _ if s.is_empty() => continue,
                _ if s.starts_with('=') => formula(s),
                Ok(n) => num(n),
                Err(_) => text(s),
            };
            sh.set(r as u32, c as u32, cell);
        }
    }
}

fn book(rows: &[&[&str]]) -> Workbook {
    let mut wb = Workbook::new_blank();
    fill(&mut wb.sheets[0], rows);
    wb
}

fn styled(wb: &mut Workbook, format: &str) -> u16 {
    wb.styles.intern(CellStyle { format: format.into(), ..Default::default() })
}

fn close(v: &Value, want: f64) -> bool {
    matches!(v, Value::Number(n) if (n - want).abs() <= want.abs() * 1e-9)
}

/// Replaces text in one part of a saved workbook, the way another program would rewrite it.
fn rewrite(path: &Path, part: &str, edit: impl Fn(String) -> String) {
    let old = String::from_utf8(xlsx::read_part(path, part).unwrap()).unwrap();
    let new = edit(old.clone());
    assert_ne!(old, new, "{part} was not changed");
    crate::patch::append_entry(path, part, new.as_bytes()).unwrap();
}

// ---- recalculation ----

#[test]
fn m5p1_44_displayed_precision_applies_to_the_first_result_of_a_new_spill() {
    let (rows, fillers) = (1024u32, 2500u32);
    let build = || {
        let mut wb = Workbook::new_blank();
        wb.precision_as_displayed = true;
        let two = styled(&mut wb, "0.00");
        let sh = &mut wb.sheets[0];
        sh.set(0, 0, formula("=SEQUENCE(2)"));
        for r in 0..rows {
            sh.set(r, 1, formula("=$A$2/3"));
            sh.set_style(r, 1, two);
            sh.set(r, 2, formula(&format!("=B{}*100", r + 1)));
        }
        for r in 0..fillers {
            sh.set(r, 4, formula("=1+1"));
        }
        wb
    };
    let check = |wb: &Workbook, step: &str| {
        let sh = wb.sheet(0);
        for r in [0, 1, rows / 2, rows - 1] {
            assert_eq!(sh.value(r, 1), Value::Number(0.67), "{step}: B{}", r + 1);
            assert_eq!(sh.value(r, 2), Value::Number(67.0), "{step}: C{}", r + 1);
        }
    };
    for manual in [false, true] {
        let mut wb = build();
        wb.calc_manual = manual;
        recalc_all_force(&mut wb);
        check(&wb, "first");
        let mut disk = reopen(&wb);
        check(&disk, "reopened");
        recalc_all_force(&mut disk);
        check(&disk, "calculated again");
    }
}

#[test]
fn m5p1_39_installed_cells_renew_the_ranges_read_from_a_linked_workbook() {
    for rows in [1u32, 1024] {
        let mut wb = Workbook::new_blank();
        wb.links.push(ExternalBook {
            index: 1,
            target: "Price.xlsx".into(),
            sheets: vec!["Data".into()],
            ..Default::default()
        });
        for r in 0..rows {
            wb.sheets[0].set(r, 0, formula("=[1]Data!B2"));
        }
        let reads = |wb: &Workbook| {
            let book = &wb.links[0];
            let used = xlinks::build_book_filters(wb)[0].resolve(&book.sheets, &book.defined_names);
            (used.includes_cell(0, 1, 1), used.includes_cell(0, 2, 2))
        };
        assert_eq!(reads(&wb), (true, false));
        let mut staged = wb.sheets[0].search_snapshot();
        for r in 0..rows {
            staged.set(r, 0, formula("=[1]Data!C3"));
        }
        wb.sheets[0].take_row_changes(&mut staged);
        assert_eq!(wb.sheets[0].formula_of(rows - 1, 0), Some("=[1]Data!C3"));
        assert_eq!(reads(&wb), (false, true), "{rows} rows");
    }
}

// ---- text that only looks like a number ----

const MISGROUPED: [&str; 9] =
    ["12,34", "1,2", "1,2,3", "1.2,34", "1,,20", "1,,000", "12,34%", ",123", "-1,23"];

#[test]
fn m5p1_147_wrong_digit_groups_are_not_numbers() {
    for s in MISGROUPED {
        assert!(!crate::errors::looks_numeric(s), "{s}");
    }
    for s in ["1,234", "1,000.01", "1,234,567.89", "-1,234", "1,234%", "¥1,234", "00123", "12.5%"] {
        assert!(crate::errors::looks_numeric(s), "{s}");
    }
}

#[test]
fn m5p1_147_merging_by_header_leaves_wrong_digit_groups_out_of_the_total() {
    use crate::merge_tables::*;
    let total = |amount: &str| {
        let mut wb = book(&[&["编号", "金额"], &["A", ""], &["A", "10"]]);
        wb.sheets[0].set(1, 1, text(amount));
        let source = [MergeSource {
            book_label: "x.xlsx".into(),
            book_stem: "x".into(),
            book: &wb,
            sheet_index: 0,
            is_current_book: false,
        }];
        let opts = MergeOptions {
            mode: MergeMode::AggregateByKey,
            header_mode: HeaderMode::ManualRow(1),
            include_source_cols: false,
            include_grand_total: false,
            agg_key_columns: vec!["编号".into()],
            agg_value_columns: vec![AggregateColumnSpec {
                header_key: "金额".into(),
                title: "金额".into(),
                func: AggregateFunc::Sum,
            }],
            target: MergeTarget::NewWorkbook,
            ..Default::default()
        };
        let done = execute_sources(&source, DateSystem::D1900, &opts, &SplitControl::default()).unwrap();
        let warnings = done.warnings.join("\n");
        let out = build_detached_workbook(done, DateSystem::D1900, "合并".into());
        (out.sheet(0).value(1, 1), warnings)
    };
    for s in MISGROUPED {
        let (sum, warnings) = total(s);
        assert_eq!(sum, Value::Number(10.0), "{s}");
        assert!(warnings.contains(s), "{s}: {warnings:?}");
    }
    for (s, want) in [("1,234", 1244.0), ("1,234.56", 1244.56), ("25", 35.0)] {
        let (sum, warnings) = total(s);
        assert_eq!((sum, warnings.as_str()), (Value::Number(want), ""), "{s}");
    }
}

// ---- hidden rows ----

#[test]
fn m5p1_216_rows_shown_by_another_program_count_in_the_subtotal_again() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hidden.xlsx");
    let mut wb = book(&[
        &["10", "=SUBTOTAL(109,A1:A3)", "=SUBTOTAL(9,A1:A3)", "=SUM(A1:A3)"],
        &["20"],
        &["30"],
    ]);
    wb.sheets[0].hidden_rows_user.insert_range(1, 2);
    // Rows below the data are hidden too and stay hidden.
    wb.sheets[0].hidden_rows_user.insert_range(100, 5_000);
    recalc_all_force(&mut wb);
    xlsx::save(&path, &wb).unwrap();
    let sums = |wb: &Workbook| [1, 2, 3].map(|c| wb.sheet(0).value(0, c));
    let kept = xlsx::load(&path).unwrap();
    assert_eq!(kept.sheet(0).hidden_rows_user.intervals(), &[(1, 2), (100, 5_000)]);

    // The other program shows row 2 and does not know the marker that lists hidden rows.
    rewrite(&path, "xl/worksheets/sheet1.xml", |xml| {
        let at = xml.find("<row r=\"2\"").unwrap();
        let end = at + xml[at..].find('>').unwrap();
        let row = xml[at..end].replace(" hidden=\"1\"", "");
        format!("{}{row}{}", &xml[..at], &xml[end..])
    });
    let mut back = xlsx::load(&path).unwrap();
    assert_eq!(back.sheet(0).hidden_rows_user.intervals(), &[(2, 2), (100, 5_000)]);
    recalc_all_force(&mut back);
    assert_eq!(sums(&back), [30.0, 60.0, 60.0].map(Value::Number));
    back.sheets[0].set(0, 0, num(11.0));
    recalc_all(&mut back);
    let mut again = reopen(&back);
    assert_eq!(sums(&again), [31.0, 61.0, 61.0].map(Value::Number));
    recalc_all_force(&mut again);
    assert_eq!(sums(&again), [31.0, 61.0, 61.0].map(Value::Number));
}

#[test]
fn m5p1_216_a_row_both_filtered_and_hidden_follows_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("overlap.xlsx");
    let mut wb = book(&[&["Tag", "Sum"], &["keep", "10"], &["drop", "20"], &["keep", "30"], &["keep", "40"]]);
    wb.sheets[0].set(0, 3, formula("=SUBTOTAL(109,B2:B5)"));
    let mut f = Filter::new(0, 0, 4, 1);
    f.allows.insert(0, ["keep".to_string()].into_iter().collect());
    wb.sheets[0].filter = Some(f);
    // Row 3 is hidden twice, row 4 by hand only.
    wb.sheets[0].hidden_rows_user.insert_range(2, 3);
    wb.refresh_sheet_filter_rows(0);
    recalc_all_force(&mut wb);
    xlsx::save(&path, &wb).unwrap();
    let kept = xlsx::load(&path).unwrap();
    assert_eq!(kept.sheet(0).hidden_rows_user.intervals(), &[(2, 3)]);
    assert_eq!(kept.sheet(0).hidden_rows.intervals(), &[(2, 2)]);
    assert_eq!(kept.sheet(0).value(0, 3), Value::Number(50.0));

    rewrite(&path, "xl/worksheets/sheet1.xml", |xml| {
        let at = xml.find("<row r=\"4\"").unwrap();
        let end = at + xml[at..].find('>').unwrap();
        let row = xml[at..end].replace(" hidden=\"1\"", "");
        format!("{}{row}{}", &xml[..at], &xml[end..])
    });
    let mut back = xlsx::load(&path).unwrap();
    assert_eq!(back.sheet(0).hidden_rows_user.intervals(), &[(2, 2)]);
    assert_eq!(back.sheet(0).hidden_rows.intervals(), &[(2, 2)]);
    recalc_all_force(&mut back);
    assert_eq!(back.sheet(0).value(0, 3), Value::Number(80.0));
}

#[test]
fn m5p1_440_a_filter_follows_the_value_when_the_number_format_changes() {
    let build = |values: &[&str], key: &str| {
        let mut wb = book(&[&["Amount"]]);
        for (r, v) in values.iter().enumerate() {
            wb.sheets[0].set(r as u32 + 1, 0, num(v.parse().unwrap()));
        }
        let last = values.len() as u32;
        wb.sheets[0].set(0, 2, formula(&format!("=SUBTOTAL(9,A2:A{})", last + 1)));
        let mut f = Filter::new(0, 0, last, 0);
        f.allows.insert(0, [key.to_string()].into_iter().collect());
        wb.sheets[0].filter = Some(f);
        wb.refresh_sheet_filter_rows(0);
        recalc_all_force(&mut wb);
        wb
    };
    let restyle = |wb: &mut Workbook, format: &str, rows: std::ops::RangeInclusive<u32>| {
        let id = styled(wb, format);
        for r in rows {
            wb.sheets[0].set_style(r, 0, id);
        }
    };
    let labels = |wb: &Workbook| {
        let sh = wb.sheet(0);
        let f = sh.filter.as_ref().unwrap();
        crate::sort_filter::resolve_filter_allow_display_labels(
            sh, f.range, 0, &wb.styles, wb.date_system, &f.allows[&0],
        )
    };
    let check = |mut wb: Workbook, hidden: &[(u32, u32)], sum: f64, shown: &[&str], case: &str| {
        for step in ["reapplied", "reopened", "saved twice"] {
            wb.refresh_sheet_filter_rows(0);
            recalc_all_force(&mut wb);
            assert_eq!(wb.sheet(0).hidden_rows.intervals(), hidden, "{case} {step}");
            assert_eq!(wb.sheet(0).value(0, 2), Value::Number(sum), "{case} {step}");
            assert_eq!(labels(&wb), shown, "{case} {step}");
            wb = reopen(&wb);
            assert_eq!(wb.sheet(0).hidden_rows.intervals(), hidden, "{case} {step} on disk");
            assert_eq!(wb.sheet(0).value(0, 2), Value::Number(sum), "{case} {step} on disk");
        }
    };
    let amounts = ["0.125", "0.25", "0.5"];
    // The whole column or only the chosen cell becomes a percentage.
    for rows in [1..=3, 1..=1] {
        let mut wb = build(&amounts, "0.125");
        restyle(&mut wb, "0.0%", rows);
        check(wb, &[(2, 3)], 0.125, &["12.5%"], "percent");
    }
    // A key chosen from an already formatted list, then shown with more digits or none.
    for (format, shown) in [("0.00%", "12.50%"), ("0.000", "0.125"), ("General", "0.125")] {
        let mut wb = build(&amounts, "12.5%");
        restyle(&mut wb, format, 1..=3);
        check(wb, &[(2, 3)], 0.125, &[shown], format);
    }
    // One value shown two ways: both rows stay.
    let mut wb = build(&["0.125", "0.25", "0.125"], "0.125");
    restyle(&mut wb, "0.0%", 1..=1);
    restyle(&mut wb, "0.00%", 3..=3);
    check(wb, &[(2, 2)], 0.25, &["12.5%", "12.50%"], "two formats");
    // A label still on screen keeps its meaning: "12" is 12.4 here and never the cell shown as 12.00.
    let mut wb = build(&["12.4", "12", "7"], "12");
    restyle(&mut wb, "0", 1..=1);
    restyle(&mut wb, "0.00", 2..=3);
    check(wb, &[(2, 3)], 12.4, &["12"], "label in use");
    // An unchanged format stays as it was.
    check(build(&amounts, "0.125"), &[(2, 3)], 0.125, &["0.125"], "unchanged");
}

// ---- cross table to and fro ----

#[test]
fn m5p1_375_small_amounts_survive_turning_a_list_into_a_cross_table() {
    use crate::table_reshape::*;
    let n = 1000u32;
    for (amount, agg) in [
        (1e-12, AggFunc::Sum),
        (-1e-12, AggFunc::Sum),
        (5e-13, AggFunc::Min),
        (5e-13, AggFunc::Max),
        (-5e-13, AggFunc::Average),
        (1.0000000000002, AggFunc::Sum),
    ] {
        let mut wb = book(&[&["Group", "Label", "UnitCost"]]);
        for r in 1..=n {
            let sh = &mut wb.sheets[0];
            sh.set(r, 0, text("A"));
            sh.set(r, 1, text(&format!("K{r}")));
            sh.set(r, 2, num(amount));
        }
        let layout = sheet_split::detect_layout(wb.sheet(0), (0, 0)).unwrap();
        let req = ReshapeRequest::PivotExpand(PivotExpandRequest {
            layout,
            row_keys: vec![0],
            col_field: 1,
            value_field: Some(2),
            agg,
            join_sep: "、".into(),
            join_dedup: true,
            col_order: ColumnOrder::FirstSeen,
            blank_fill: BlankFill::Empty,
            add_row_total: agg == AggFunc::Sum,
            add_col_total: agg == AggFunc::Sum,
            skip_totals: true,
            visible_only: true,
        });
        let (out, _) =
            build_new_workbook(wb, 0, true, &req, "Result", "Draft".into(), &Default::default()).unwrap();
        let check = |wb: &Workbook, step: &str| {
            let sh = wb.sheet(0);
            for c in [1, n / 2, n] {
                assert_eq!(sh.value(1, c), Value::Number(amount), "{agg:?} {amount:e} {step}");
            }
            if agg == AggFunc::Sum {
                for r in [1, 2] {
                    let total = sh.value(r, n + 1);
                    assert!(close(&total, amount * f64::from(n)), "{amount:e} {step}: {total:?}");
                }
            }
        };
        check(&out, "result");
        let mut disk = reopen(&out);
        check(&disk, "reopened");
        recalc_all_force(&mut disk);
        check(&disk, "calculated");
    }
}

// ---- linked workbooks ----

#[test]
fn m5p1_265_every_name_of_a_linked_workbook_reads_its_cell() {
    let dir = tempfile::tempdir().unwrap();
    for count in [64u32, 65, 120] {
        let mut source = Workbook::new_blank();
        source.sheets[0].name = "Data".into();
        source.names_dirty = true;
        let mut wb = Workbook::new_blank();
        for i in 0..count {
            source.sheets[0].set(i, 0, num(100.0 + f64::from(i)));
            source.names.push((format!("Price_{i}"), None, format!("Data!$A${}", i + 1)));
            wb.sheets[0].set(i, 0, formula(&format!("=[1]!Price_{i}")));
        }
        // Names that only lead back to each other have to end somewhere.
        source.names.push(("Ring_a".into(), None, "Ring_b".into()));
        source.names.push(("Ring_b".into(), None, "Ring_a".into()));
        wb.sheets[0].set(0, 1, formula("=IFERROR([1]!Ring_a,-1)"));
        // A chain is one name deep per step and is followed to its cell.
        source.names.push(("Chain_0".into(), None, "Data!$A$3".into()));
        for i in 1..100 {
            source.names.push((format!("Chain_{i}"), None, format!("Chain_{}", i - 1)));
        }
        let name = format!("names{count}.xlsx");
        xlsx::save_atomic(&dir.path().join(&name), &source).unwrap();
        wb.links.push(ExternalBook {
            index: 1,
            target: name,
            sheets: vec!["Data".into()],
            defined_names: source.names.clone(),
            ..Default::default()
        });
        let path = dir.path().join(format!("used{count}.xlsx"));
        wb.path = Some(path.clone());
        let check = |wb: &Workbook, step: &str| {
            let book = &wb.links[0];
            let used = xlinks::build_book_filters(wb)[0].resolve(&book.sheets, &book.defined_names);
            let wrong: Vec<u32> = (0..count)
                .filter(|&i| {
                    !used.includes_cell(0, i, 0)
                        || wb.sheet(0).value(i, 0) != Value::Number(100.0 + f64::from(i))
                })
                .collect();
            assert!(wrong.is_empty(), "{count} names, {step}: {wrong:?}");
        };
        assert_eq!(xlinks::refresh(&mut wb).ok, 1);
        recalc_all_force(&mut wb);
        check(&wb, "refreshed");
        xlsx::save_atomic(&path, &wb).unwrap();
        let mut disk = xlsx::load(&path).unwrap();
        check(&disk, "reopened");
        recalc_all_force(&mut disk);
        check(&disk, "calculated");
        assert_eq!(xlinks::refresh(&mut disk).ok, 1);
        recalc_all_force(&mut disk);
        check(&disk, "refreshed again");

        let mut chained = Workbook::new_blank();
        chained.links = wb.links.clone();
        chained.path = wb.path.clone();
        chained.sheets[0].set(0, 0, formula("=[1]!Chain_40"));
        assert_eq!(xlinks::refresh(&mut chained).ok, 1);
        recalc_all_force(&mut chained);
        assert_eq!(chained.sheet(0).value(0, 0), Value::Number(102.0));
    }
}

#[test]
fn m5p1_54_a_closed_source_workbook_reads_like_an_open_one() {
    let dir = tempfile::tempdir().unwrap();
    for system in [DateSystem::D1900, DateSystem::D1904] {
        let serial = if system == DateSystem::D1904 { 46174.0 - 1462.0 } else { 46174.0 };
        let mut source = book(&[&["1", "shared", "x", "x", "x"], &["46174", "", "A", "_x0041_"]]);
        source.sheets[0].name = "Data".into();
        source.date_system = system;
        source.sheets[0].set(1, 0, num(serial));
        let name = format!("source{}.xlsx", u8::from(system == DateSystem::D1904));
        let path = dir.path().join(&name);
        xlsx::save_atomic(&path, &source).unwrap();
        // Other programs store ISO dates and keep short texts inside the cell.
        rewrite(&path, "xl/worksheets/sheet1.xml", |xml| {
            let at = xml.find("<row r=\"1\"").unwrap();
            let start = at + xml[at..].find('>').unwrap() + 1;
            let end = start + xml[start..].find("</row>").unwrap();
            format!(
                "{}{}{}",
                &xml[..start],
                concat!(
                    r#"<c r="A1" t="d"><v>2026-06-01</v></c>"#,
                    r#"<c r="B1" t="inlineStr"><is><t>_x005F_x0041_</t></is></c>"#,
                    r#"<c r="C1" t="inlineStr"><is><t>_x0041_</t></is></c>"#,
                    r#"<c r="D1" t="str"><v>_x0042_</v></c>"#,
                    r#"<c r="E1" t="inlineStr"><is><r><t>_x0041_</t></r><r><t>b</t></r></is></c>"#,
                ),
                &xml[end..]
            )
        });
        let mut wb = Workbook::new_blank();
        wb.date_system = system;
        wb.path = Some(dir.path().join("report.xlsx"));
        wb.links.push(ExternalBook {
            index: 1,
            target: name.clone(),
            sheets: vec!["Data".into()],
            ..Default::default()
        });
        let formulas = [
            "=ISNUMBER([1]Data!A1)",
            "=ISNUMBER([1]Data!A2)",
            "=SUM([1]Data!A1:A2)",
            "=[1]Data!C1=[1]Data!C2",
            "=[1]Data!B1",
            "=[1]Data!D1",
            "=[1]Data!E1",
            "=[1]Data!D2",
        ];
        for (c, f) in formulas.iter().enumerate() {
            wb.sheets[0].set(0, c as u32, formula(f));
        }
        let want = [
            Value::Bool(true),
            Value::Bool(true),
            Value::Number(serial * 2.0),
            Value::Bool(true),
            Value::text("_x0041_"),
            Value::text("B"),
            Value::text("Ab"),
            Value::text("_x0041_"),
        ];
        let row = |wb: &Workbook| [0, 1, 2, 3, 4, 5, 6, 7].map(|c| wb.sheet(0).value(0, c));

        let mut open = wb.clone();
        let watch = xlinks::build_book_filters(&open);
        let live = xlsx::load(&path).unwrap();
        xlinks::sync_open_link(&mut open.links[0], &live, &watch[0], &mut None);
        recalc_all_force(&mut open);
        assert_eq!(row(&open), want, "{system:?} source open");

        assert_eq!(xlinks::refresh(&mut wb).ok, 1);
        recalc_all_force(&mut wb);
        assert_eq!(row(&wb), want, "{system:?} source closed");
        let mut disk = reopen(&wb);
        recalc_all_force(&mut disk);
        assert_eq!(row(&disk), want, "{system:?} report reopened");
    }
}

// ---- references rewritten with their table ----

#[test]
fn m5p1_346_a_plain_table_name_follows_its_table_into_a_range() {
    let mut wb = book(&[&["Id", "Amount"], &["1", "100"], &["2", "200"], &["3", "300"]]);
    wb.sheets[0].name = "Data".into();
    wb.sheets.push(Sheet::new("Report"));
    let make = TableIntent::MakeTable { sheet: 0, range: (0, 0, 3, 1), style_name: None, paint_cells: false };
    WorkbookTx::execute(&mut wb, TxIntent::from_table(make), (0, 0, 0)).unwrap();
    let table = wb.sheet(0).tables[0].name.clone();
    assert_eq!(table, "Table1");
    let cases = [
        ("=SUM(Table1)", "=SUM('Data'!A2:B4)", Value::Number(606.0)),
        ("=SUM(Table1[#Data])", "=SUM('Data'!A2:B4)", Value::Number(606.0)),
        ("=ROWS(table1)+COLUMNS(TABLE1)", "=ROWS('Data'!A2:B4)+COLUMNS('Data'!A2:B4)", Value::Number(5.0)),
        ("=SUM(Table1,Table1[Amount])", "=SUM('Data'!A2:B4,'Data'!B2:B4)", Value::Number(1206.0)),
        ("=\"Table1\"&SUM(Table1)", "=\"Table1\"&SUM('Data'!A2:B4)", Value::text("Table1606")),
        ("=LET(Table1,7,Table1+1)", "=LET(Table1,7,Table1+1)", Value::Number(8.0)),
        ("=SUM(Table1 Table1[Amount])", "=SUM('Data'!A2:B4 'Data'!B2:B4)", Value::Number(600.0)),
        ("=Table12+1", "=Table12+1", Value::Error(crate::formula::ErrKind::Name)),
    ];
    for (r, (f, _, _)) in cases.iter().enumerate() {
        wb.sheets[1].set(r as u32, 0, formula(f));
        wb.sheets[0].set(r as u32, 5, formula(f));
    }
    wb.names.push(("All".into(), None, "Table1".into()));
    wb.names_dirty = true;
    wb.sheets[1].set(0, 2, formula("=SUM(All)"));
    recalc_all_force(&mut wb);
    // On the sheet of the table the cells need no sheet name.
    let check = |wb: &Workbook, converted: bool, step: &str| {
        for (r, (before, after, value)) in cases.iter().enumerate() {
            let want = if converted { after } else { before };
            let r = r as u32;
            assert_eq!(wb.sheet(1).formula_of(r, 0), Some(*want), "{step}");
            let local = wb.sheet(0).formula_of(r, 5).unwrap();
            assert_eq!(local, want.replace("'Data'!", ""), "{step}");
            for v in [wb.sheet(1).value(r, 0), wb.sheet(0).value(r, 5)] {
                assert_eq!(&v, value, "{step}: {before}");
            }
        }
        assert_eq!(wb.sheet(1).value(0, 2), Value::Number(606.0), "{step}: a name for the table");
        assert_eq!(wb.sheet(0).tables.len(), usize::from(!converted), "{step}");
    };
    check(&wb, false, "table");
    let mut undo = UndoStack::new();
    let to_range = TableIntent::ConvertToRange { sheet: 0, table_name: table };
    undo.push_tx(WorkbookTx::execute(&mut wb, TxIntent::from_table(to_range), (0, 0, 0)).unwrap());
    recalc_all_force(&mut wb);
    check(&wb, true, "converted");
    let mut disk = reopen(&wb);
    check(&disk, true, "reopened");
    recalc_all_force(&mut disk);
    check(&disk, true, "calculated");
    assert_eq!(undo.undo_workbook(&mut wb, |_, _, _, _| true).unwrap().skipped, 0);
    recalc_all_force(&mut wb);
    check(&wb, false, "undone");
    assert_eq!(undo.redo_workbook(&mut wb, |_, _, _, _| true).unwrap().skipped, 0);
    recalc_all_force(&mut wb);
    check(&wb, true, "redone");
}

#[test]
fn m5p1_1305_a_total_that_names_its_own_sheet_is_kept_in_every_part() {
    use sheet_split::*;
    // A literal resembling a sheet qualifier remains part of its string.
    assert_eq!(
        crate::refs::drop_sheet_qualifier("=SUM(Source!B2:B4)&\"'\n'!\"", "Source"),
        "=SUM(B2:B4)&\"'\n'!\"",
    );
    let dir = tempfile::tempdir().unwrap();
    for (sheet, footer, want) in [
        ("Source", "=SUM(B2:B4)", Some(["30", "20"])),
        ("Source", "=SUM(Source!B2:B4)", Some(["30", "20"])),
        ("Source", "=SUM('Source'!$B$2:$B$4)", Some(["30", "20"])),
        ("Source", "=SUM(source!B2:B4)", Some(["30", "20"])),
        ("Source", "=ROUND(SUM(Source!B2:B4),2)", Some(["30", "20"])),
        ("明细", "=SUM(明细!B2:B4)", Some(["30", "20"])),
        ("A B", "=SUM('A B'!B2:B4)", Some(["30", "20"])),
        ("Source", "=SUM(B2:B4)*Rate!A1", None),
    ] {
        let mut wb = book(&[&["Department", "Value"], &["A", "13"], &["B", "20"], &["A", "17"], &["合计", footer]]);
        wb.sheets[0].name = sheet.into();
        let mut rate = Sheet::new("Rate");
        rate.set(0, 0, num(2.0));
        wb.sheets.push(rate);
        recalc_all_force(&mut wb);
        let (wb, src) = prepare_source(wb, 0, true);
        let req = SplitRequest {
            layout: detect_layout(&src, (0, 0)).unwrap(),
            by: SplitBy::Columns(vec![SplitKey { col: 0, part: DatePart::Value }]),
            blanks: BlankKeys::Separate,
            skip_totals: true,
            visible_only: false,
            keep_titles: true,
            keep_formulas: false,
            keep_footer: true,
        };
        let ctl = SplitControl::default();
        let plan = plan_split(&src, &wb.styles, wb.date_system, &req, &ctl).unwrap();
        assert_eq!((plan.groups.len(), plan.footer_rows), (2, 1), "{footer}");
        let chosen = [0, 1];
        let parts = name_parts(&plan, &chosen, "{组名}", &src.name, &mut Default::default());
        let files = ["one".to_string(), "two".to_string()];
        export_files(&wb, &src, &plan, &parts, &files, dir.path(), &ctl).unwrap();
        for (i, file) in files.iter().enumerate() {
            let path = dir.path().join(format!("{file}.xlsx"));
            let mut part = xlsx::load(&path).unwrap();
            let total = plan.group_rows(i).len() as u32 + 1;
            if let Some(want) = want {
                let want: f64 = want[i].parse().unwrap();
                let kept = part.sheet(0).formula_of(total, 1).unwrap_or_default().to_owned();
                assert!(kept.contains("SUM("), "{footer} part {i}: {kept:?}");
                assert_eq!(part.sheet(0).value(total, 1), Value::Number(want), "{footer} part {i}");
                recalc_all_force(&mut part);
                assert_eq!(part.sheet(0).value(total, 1), Value::Number(want), "{kept} part {i}");
            } else {
                // Another sheet is not part of the file, so its total is not carried over as a formula.
                assert_eq!(part.sheet(0).formula_of(total, 1), None, "{footer} part {i}");
            }
            std::fs::remove_file(&path).unwrap();
        }
    }
}
