//! Displayed-precision edits recompute only their dependents. Every incremental result must
//! equal a full recalculation, including the rounding each reader sees.
use sheetcore::formula::{self, FValue, InteractiveRecalc, deps::Deps};
use sheetcore::{Cell, Sheet, Value, Workbook};

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

fn number(sheet: &mut Sheet, r: u32, c: u32, n: f64) {
    sheet.set(
        r,
        c,
        Cell {
            value: Value::Number(n),
            formula: None,
        },
    );
}

fn style(wb: &mut Workbook, format: &str) -> u16 {
    let mut style = wb.styles.get(0).clone();
    style.format = format.into();
    wb.styles.intern(style)
}

fn assert_same_as_full(wb: &Workbook, context: &str) {
    let mut full = wb.clone();
    formula::recalc_all_force(&mut full);
    for (si, (live, full)) in wb.sheets.iter().zip(&full.sheets).enumerate() {
        assert_eq!(live.iter().count(), full.iter().count(), "{context}: sheet {si}");
        for (key, cell) in full.iter() {
            assert_eq!(
                live.value(key.row, key.col),
                cell.value,
                "{context}: sheet {si} {key:?} {:?}",
                cell.formula
            );
        }
    }
}

/// Inputs A:C, row formulas D:F, aggregates on a second sheet and a long rounded chain.
fn ledger(rows: u32) -> Workbook {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Data".into();
    wb.sheets.push(Sheet::new("Totals"));
    let formats = ["0", "0.0", "0.00", "General", "0.0%", "#,##0,"].map(|f| style(&mut wb, f));
    for r in 0..rows {
        for c in 0..3 {
            number(&mut wb.sheets[0], r, c, f64::from(r * 7 + c * 3) * 1.23456);
        }
        let n = r + 1;
        for (c, text) in [
            (3, format!("=A{n}*B{n}/7")),
            (4, format!("=D{n}+C{n}/3")),
            (5, format!("=IF(E{n}>40,ROUND(E{n}/3,4),D{n}*1.1)")),
        ] {
            formula::set_formula(&mut wb.sheets[0], r, c, &text, FValue::Empty);
        }
        for c in 0..6 {
            let id = formats[((r * 5 + c) % 6) as usize];
            wb.sheets[0].set_style(r, c, id);
        }
    }
    let totals = [
        format!("=SUM(Data!D1:D{rows})"),
        format!("=SUMIF(Data!A1:A{rows},\">50\",Data!F1:F{rows})"),
        format!("=VLOOKUP(Data!A3,Data!A1:F{rows},5,FALSE)"),
        "=A1/A2+A3".into(),
        format!("=AVERAGE(Data!E1:E{rows})*A4"),
        format!("=COUNTIF(Data!F1:F{rows},\">10\")"),
    ];
    for (r, text) in totals.iter().enumerate() {
        formula::set_formula(&mut wb.sheets[1], r as u32, 0, text, FValue::Empty);
        wb.sheets[1].set_style(r as u32, 0, formats[r]);
    }
    // Longer than the threshold of the unrounded forward-chain evaluator.
    number(&mut wb.sheets[1], 0, 3, 1.2345);
    wb.sheets[1].set_style(0, 3, formats[2]);
    for r in 1..400u32 {
        formula::set_formula(
            &mut wb.sheets[1],
            r,
            3,
            &format!("=D{r}*1.003+0.004"),
            FValue::Empty,
        );
        wb.sheets[1].set_style(r, 3, formats[2]);
    }
    wb.precision_as_displayed = true;
    formula::recalc_all_force(&mut wb);
    wb
}

#[test]
fn random_edits_match_a_full_recalculation() {
    for seed in 1..=6u64 {
        let mut rng = Rng(seed * 0x9E37_79B9);
        let mut wb = ledger(60);
        let mut deps = Deps::build_after_recalc(&wb);
        let formulas: usize = wb.sheets.iter().map(Sheet::formula_count).sum();
        for step in 0..40 {
            let n = rng.below(1_000_000) as f64 / 777.0;
            let mut seeds = Vec::new();
            for _ in 0..=rng.below(3) {
                let (r, c) = (rng.below(60) as u32, rng.below(4) as u32);
                if c < 3 {
                    number(&mut wb.sheets[0], r, c, n);
                } else {
                    let text = format!("=A{}-B{}/{}", r + 1, rng.below(60) + 1, rng.below(9) + 2);
                    formula::set_formula(&mut wb.sheets[0], r, 3, &text, FValue::Empty);
                }
                seeds.push((0, r, c));
            }
            if step % 7 == 0 {
                number(&mut wb.sheets[1], 0, 3, n / 100.0);
                seeds.push((1, 0, 3));
            }
            seeds.sort_unstable();
            seeds.dedup();
            for &(s, r, c) in &seeds {
                deps.update_cell(&wb, (s, r, c));
            }
            let evaluated = formula::recalc_dirty(&mut wb, &deps, &seeds);
            assert!(evaluated < formulas, "seed {seed} step {step} recalculated everything");
            assert_same_as_full(&wb, &format!("seed {seed} step {step}"));
        }
    }
}

#[test]
fn edited_constants_are_rounded_before_dependents_read_them() {
    let mut wb = ledger(20);
    let deps = Deps::build_after_recalc(&wb);
    let whole = style(&mut wb, "0");
    wb.sheets[0].set_style(4, 0, whole);
    formula::recalc_all_force(&mut wb);
    number(&mut wb.sheets[0], 4, 0, 12.75);
    let evaluated = formula::recalc_dirty(&mut wb, &deps, &[(0, 4, 0)]);
    assert!(evaluated < 20, "{evaluated}");
    assert_eq!(wb.sheets[0].value(4, 0), Value::Number(13.0));
    assert_same_as_full(&wb, "rounded input");
}

#[test]
fn spilled_results_keep_the_format_of_each_cell() {
    let mut wb = ledger(20);
    let (whole, tenth) = (style(&mut wb, "0"), style(&mut wb, "0.0"));
    formula::set_formula(&mut wb.sheets[1], 0, 6, "=Data!B1:B4/3", FValue::Empty);
    formula::set_formula(&mut wb.sheets[1], 0, 7, "=SUM(G1:G4)", FValue::Empty);
    for r in 0..4 {
        wb.sheets[1].set_style(r, 6, if r % 2 == 0 { whole } else { tenth });
    }
    formula::recalc_all_force(&mut wb);
    let deps = Deps::build_after_recalc(&wb);
    for n in [5.55, 91.27, 0.4] {
        number(&mut wb.sheets[0], 1, 1, n);
        formula::recalc_dirty(&mut wb, &deps, &[(0, 1, 1)]);
        assert_same_as_full(&wb, "spill");
    }
}

#[test]
fn format_changes_and_enabling_the_mode_require_a_full_recalculation() {
    let mut wb = ledger(20);
    let deps = Deps::build_after_recalc(&wb);
    let formulas: usize = wb.sheets.iter().map(Sheet::formula_count).sum();
    // A format changed elsewhere must not be hidden by an unrelated edit.
    let whole = style(&mut wb, "0");
    wb.sheets[0].set_style(7, 3, whole);
    number(&mut wb.sheets[0], 2, 1, 3.3);
    assert_eq!(formula::recalc_dirty(&mut wb, &deps, &[(0, 2, 1)]), formulas);
    assert_same_as_full(&wb, "after restyling");
    number(&mut wb.sheets[0], 2, 1, 4.4);
    assert!(formula::recalc_dirty(&mut wb, &deps, &[(0, 2, 1)]) < formulas);
    assert_same_as_full(&wb, "after the baseline was restored");

    // Caches calculated without rounding are never a baseline for the mode.
    wb.precision_as_displayed = false;
    formula::recalc_all_force(&mut wb);
    wb.precision_as_displayed = true;
    number(&mut wb.sheets[0], 2, 1, 5.5);
    assert_eq!(formula::recalc_dirty(&mut wb, &deps, &[(0, 2, 1)]), formulas);
    assert_same_as_full(&wb, "after enabling");
}

#[test]
fn values_loaded_from_a_file_are_rounded_by_the_first_edit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("unrounded.xlsx");
    // Another program may set the mode without rounding what it stored.
    let mut source = ledger(20);
    source.precision_as_displayed = false;
    number(&mut source.sheets[0], 6, 2, 1.23456);
    formula::recalc_all_force(&mut source);
    let plain = dir.path().join("plain.xlsx");
    sheetcore::xlsx::save_atomic(&plain, &source).unwrap();
    let mut input = zip::ZipArchive::new(std::fs::File::open(&plain).unwrap()).unwrap();
    let mut output = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
    for i in 0..input.len() {
        use std::io::{Read, Write};
        let mut part = input.by_index(i).unwrap();
        let mut data = Vec::new();
        part.read_to_end(&mut data).unwrap();
        let part_name = part.name().unwrap().into_owned();
        if part_name == "xl/workbook.xml" {
            let xml = String::from_utf8(data).unwrap();
            assert!(xml.contains("<calcPr "));
            data = xml.replacen("<calcPr ", "<calcPr fullPrecision=\"0\" ", 1).into_bytes();
        }
        output
            .start_file(&part_name, zip::write::SimpleFileOptions::default())
            .unwrap();
        output.write_all(&data).unwrap();
    }
    output.finish().unwrap();

    let mut wb = sheetcore::xlsx::load(&path).unwrap();
    assert!(wb.precision_as_displayed);
    assert_eq!(wb.sheets[0].value(6, 2), Value::Number(1.23456));
    // The application trusts the stored results and marks them current.
    wb.mark_recalc_synced();
    let deps = Deps::build_after_recalc(&wb);
    let formulas: usize = wb.sheets.iter().map(Sheet::formula_count).sum();
    number(&mut wb.sheets[0], 2, 1, 4.4);
    assert_eq!(formula::recalc_dirty(&mut wb, &deps, &[(0, 2, 1)]), formulas);
    assert_eq!(wb.sheets[0].value(6, 2), Value::Number(1.23));
    assert_same_as_full(&wb, "first edit");
    number(&mut wb.sheets[0], 2, 1, 5.5);
    assert!(formula::recalc_dirty(&mut wb, &deps, &[(0, 2, 1)]) < formulas);
    assert_same_as_full(&wb, "second edit");
}

#[test]
fn large_workbook_edits_are_scheduled_as_incremental_work() {
    let mut wb = ledger(400);
    let deps = Deps::build_after_recalc(&wb);
    number(&mut wb.sheets[0], 9, 1, 8.765);
    let seeds = [(0, 9, 1)];
    assert_eq!(
        formula::recalc_interactive_plan(&mut wb, &deps, &seeds, true),
        InteractiveRecalc::BackgroundDirty
    );
    assert_eq!(
        formula::recalc_interactive_plan(&mut wb, &deps, &seeds, false),
        InteractiveRecalc::BackgroundFull
    );
    formula::recalc_dirty(&mut wb, &deps, &seeds);
    assert_same_as_full(&wb, "scheduled edit");
    let whole = style(&mut wb, "0");
    wb.sheets[0].set_style(3, 4, whole);
    number(&mut wb.sheets[0], 9, 1, 9.876);
    assert_eq!(
        formula::recalc_interactive_plan(&mut wb, &deps, &seeds, true),
        InteractiveRecalc::BackgroundFull
    );
}
