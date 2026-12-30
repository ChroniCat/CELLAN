#![cfg(test)]
use crate::{Cell, Sheet, Value, Workbook, xlsx};
mod lists;

fn put(wb: &mut Workbook, r: u32, c: u32, value: Value) {
    wb.sheet_mut(0).set(
        r,
        c,
        Cell {
            value,
            formula: None,
        },
    );
}

fn sample(name: &str, path: &std::path::Path) {
    if let Some(dir) = std::env::var_os("CELLAN_P2A_L_SAMPLES") {
        std::fs::copy(
            path,
            std::path::Path::new(&dir).join(format!("{name}.xlsx")),
        )
        .unwrap();
    }
}

mod conditions;
mod semantics;
mod styles;
