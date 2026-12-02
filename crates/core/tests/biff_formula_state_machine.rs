//! BIFF8 formula semantics checked at the token and workbook compiler boundaries.
#[path = "support/stress.rs"]
mod stress;

use sheetcore::Workbook;
use sheetcore::formula::{Calc, parse};
use sheetcore::xls_formula::{
    Compiler, DecodeContext, DecodeScratch, DecodedExternSheet, DecodedSupBook, Externs, NameSpace,
};
use stress::{Rng, count};

fn compile(src: &str) -> (Vec<u8>, Vec<u8>, DecodeContext) {
    let sheets = vec!["Ledger".to_owned(), "North".into(), "South".into()];
    let mut externs = Externs::default();
    let mut compiler = Compiler {
        sheets: &sheets,
        cur_sheet: 0,
        externs: &mut externs,
        names: &mut NameSpace::default(),
        books: &[],
        extra: Vec::new(),
    };
    let tokens = compiler.compile(&parse(src).unwrap()).unwrap();
    let extra = compiler.extra;
    let context = DecodeContext {
        sheets,
        supbooks: vec![DecodedSupBook::SelfBook],
        extern_sheets: externs
            .entries
            .iter()
            .map(|&(supbook, a, b)| DecodedExternSheet {
                supbook,
                first_sheet: a as i16,
                last_sheet: b as i16,
            })
            .collect(),
        ..Default::default()
    };
    (tokens, extra, context)
}

#[test]
fn rpn_grouping_is_preserved_without_display_parentheses() {
    // A postfix multiplication consumes (2+3) as its left operand.
    let tokens = [0x1e, 2, 0, 0x1e, 3, 0, 0x03, 0x1e, 4, 0, 0x05];
    let decoded = DecodeContext::default()
        .decode_rgce(&tokens, &[], (0, 0), None, &mut DecodeScratch::new())
        .unwrap();
    let wb = Workbook::new_blank();
    let mut calc = Calc::new(&wb);
    assert_eq!(
        calc.eval_node(&parse(decoded.trim_start_matches('=')).unwrap(), 0),
        calc.eval_node(&parse("20").unwrap(), 0),
        "{decoded}"
    );

    let src = "4*(1E308/1E308)";
    let (tokens, extra, ctx) = compile(src);
    let decoded = ctx
        .decode_rgce(&tokens, &extra, (0, 0), None, &mut DecodeScratch::new())
        .unwrap();
    assert_eq!(
        calc.eval_node(&parse(decoded.trim_start_matches('=')).unwrap(), 0),
        calc.eval_node(&parse(src).unwrap(), 0),
        "{decoded}"
    );
}

#[test]
fn native_function_argument_counts_round_trip_past_127() {
    for n in [127, 128, 129, 250] {
        let src = format!("SUM({})", vec!["1"; n].join(","));
        let (tokens, extra, ctx) = compile(&src);
        let decoded = ctx
            .decode_rgce(&tokens, &extra, (0, 0), None, &mut DecodeScratch::new())
            .unwrap();
        let wb = Workbook::new_blank();
        let mut calc = Calc::new(&wb);
        assert_eq!(
            calc.eval_node(&parse(decoded.trim_start_matches('=')).unwrap(), 0),
            calc.eval_node(&parse(&n.to_string()).unwrap(), 0),
            "{n} arguments"
        );
    }
}

#[test]
fn biff_formula_tokens_match_the_coordinate_and_arithmetic_models() {
    let wb = Workbook::new_blank();
    let mut calc = Calc::new(&wb);
    let mut scratch = DecodeScratch::new();
    for seed in 0..count("CELLAN_STRESS_SEEDS", 8) {
        let mut rng = Rng::new(seed);
        for step in 0..count("CELLAN_STRESS_STEPS", 28) {
            let row = rng.below(65000) as u32 + 64;
            let col = rng.below(200) as u32 + 16;
            let dr = rng.below(31) as i32 - 15;
            let dc = rng.below(23) as i32 - 11;
            let relative_row = rng.below(2) == 1;
            let relative_col = rng.below(2) == 1;
            let r = if relative_row {
                (row as i32 + dr) as u32
            } else {
                10
            };
            let c = if relative_col {
                (col as i32 + dc) as u32
            } else {
                5
            };
            let row_word = if relative_row { dr as u16 } else { 10 };
            let col_word = if relative_col {
                0x4000 | u16::from(dc as u8)
            } else {
                5
            } | if relative_row { 0x8000 } else { 0 };
            let mut tokens = vec![0x4c];
            tokens.extend_from_slice(&row_word.to_le_bytes());
            tokens.extend_from_slice(&col_word.to_le_bytes());
            let ctx = DecodeContext::default();
            let s = ctx
                .decode_rgce(
                    &tokens,
                    &[],
                    (row, col),
                    Some((row - 1, col - 1)),
                    &mut scratch,
                )
                .unwrap();
            let rp = if relative_row { "" } else { "$" };
            let cp = if relative_col { "" } else { "$" };
            let expected = format!("={cp}{}{rp}{}", sheetcore::model::col_label(c), r + 1);
            assert_eq!(s, expected, "seed {seed} step {step} shared reference");
            // Only prefixes of our bounded five-byte reference operand.
            assert!(
                ctx.decode_rgce(&tokens[..rng.below(5)], &[], (row, col), None, &mut scratch)
                    .is_err()
            );

            let a = rng.below(50) + 1;
            let b = rng.below(50) + 1;
            let c = rng.below(50) + 1;
            let sum = format!("SUM({{{a},{b};{c},{a}}})");
            let formula = match step % 4 {
                0 => format!("{sum}*({a}/{b})"),
                1 => format!("ABS(({a}-{b})*{c})"),
                2 => format!("({a}+{b})/({c}+{a})"),
                _ => format!("{a}+({b}-{c})"),
            };
            let (tokens, extra, ctx) = compile(&formula);
            let s = ctx
                .decode_rgce(&tokens, &extra, (row, col), None, &mut scratch)
                .unwrap();
            assert_eq!(
                calc.eval_node(&parse(s.trim_start_matches('=')).unwrap(), 0),
                calc.eval_node(&parse(&formula).unwrap(), 0),
                "seed {seed} step {step} {formula} became {s}"
            );
            if !extra.is_empty() {
                assert!(
                    ctx.decode_rgce(
                        &tokens,
                        &extra[..rng.below(extra.len())],
                        (row, col),
                        None,
                        &mut scratch
                    )
                    .is_err()
                );
            }

            let col_name = sheetcore::model::col_label(col);
            let span = format!(
                "SUM(North:South!{col_name}${}:${col_name}{})",
                row + 1,
                row + 2
            );
            let (tokens, extra, ctx) = compile(&span);
            let actual = ctx
                .decode_rgce(
                    &tokens,
                    &extra,
                    (row + 2, col + 1),
                    Some((row, col)),
                    &mut scratch,
                )
                .unwrap();
            let next_col = sheetcore::model::col_label(col + 1);
            let expected = format!(
                "=SUM(North:South!{next_col}${}:${col_name}{})",
                row + 1,
                row + 4
            );
            assert_eq!(actual, expected, "seed {seed} step {step} 3D reference");
        }
    }
}
