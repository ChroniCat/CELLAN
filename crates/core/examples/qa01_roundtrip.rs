//! QA-01 round-trip helper.
//!
//! This is deliberately a small command-line surface around the same core
//! load/recalculate/save calls the app uses.  It lets the Office compatibility
//! runner create a file with Excel/WPS, pass it through the project, and then
//! reopen the resulting file in the same application without driving the GUI.
//!
//! Usage: cargo run -p sheetcore --example qa01_roundtrip -- [--recalc] <input.xlsx> <output.xlsx>

use std::path::PathBuf;

fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let (recalc, input, output) = match args.as_slice() {
        [input, output] => (false, input, output),
        [flag, input, output] if flag == "--recalc" => (true, input, output),
        _ => {
            eprintln!("usage: qa01_roundtrip [--recalc] <input.xlsx> <output.xlsx>");
            std::process::exit(2);
        }
    };
    let input = PathBuf::from(input);
    let output = PathBuf::from(output);
    if output.exists() {
        eprintln!("refusing to overwrite output: {}", output.display());
        std::process::exit(2);
    }
    let mut wb = match sheetcore::xlsx::load(&input) {
        Ok(wb) => wb,
        Err(error) => {
            eprintln!("load failed: {error}");
            std::process::exit(1);
        }
    };
    if recalc {
        sheetcore::formula::recalc_all_force(&mut wb);
        wb.mark_recalc_synced();
    }
    if let Err(error) = sheetcore::xlsx::save(&output, &wb) {
        eprintln!("save failed: {error}");
        std::process::exit(1);
    }
    println!(
        "{}",
        serde_json::json!({
            "input": input,
            "output": output,
            "sheets": wb.sheets.len(),
            "date_system": format!("{:?}", wb.date_system),
        })
    );
}
