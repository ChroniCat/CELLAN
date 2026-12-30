#![cfg(test)]

use super::*;
#[test]
fn m5p2a_955_formula_products_survive_render_and_clipboard() {
    use crate::theme::{AppTheme, palette_for};
    use sheetcore::{Cell, Value};
    let _env = crate::test_env::TestEnv::new("ocr-md07b");
    let ctx = egui::Context::default();
    let pal = palette_for(AppTheme::Light);
    let mut a = crate::SheetApp::new_with_context(&ctx, None);
    a.wb.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::Number(12.),
            formula: None,
        },
    );
    let raw = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(
            egui::Pos2::ZERO,
            Vec2::new(500.0, 600.0),
        )),
        ..Default::default()
    };
    for formula in [
        "=A1*-1*100",
        "=A1*1*100",
        "=SUM(A1:A3)*0.95*1.13",
        "`=A1*-1*100`",
    ] {
        let md = format!("|用途|公式|\n|:---|---:|\n|转换|{formula}|\n");
        let mut cache = MarkdownRenderCache::default();
        let _ = ctx.run(raw.clone(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.set_width(440.);
                render_markdown_cached(ui, &mut cache, &md, 13.0, pal.text, "demo", pal);
            });
        });
        let entry = cache.entries.values().next().unwrap();
        let Some(PreparedBlock::Table(prep)) = &entry.tail[0].prepared else {
            panic!("not a table")
        };
        let tsv = prepared_table_to_tsv(prep);
        let copied = tsv.rsplit('\t').next().unwrap();
        for (col, f) in [(1, formula.trim_matches('`')), (2, copied)] {
            a.wb.sheet_mut(0).set(
                0,
                col,
                Cell {
                    value: Value::Empty,
                    formula: Some(f.trim_start_matches('=').into()),
                },
            );
        }
        sheetcore::formula::recalc_all(&mut a.wb);
        assert_eq!(copied, formula.trim_matches('`'));
        assert_eq!(prep.body_rows[0][1].inline.job.text, copied);
        assert_eq!(a.wb.sheet(0).value(0, 1), a.wb.sheet(0).value(0, 2));
    }
}
