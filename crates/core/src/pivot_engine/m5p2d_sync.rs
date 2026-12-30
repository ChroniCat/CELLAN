#![cfg(test)]
use super::*;

#[test]
fn m5p2d_sync_1415_subtotal_aggregation_styles_survive_refresh() {
    use crate::Workbook;
    use crate::m5p2d_sync::*;
    use crate::pivot::Agg;
    use crate::style::CellStyle;
    for aggs in [vec![Agg::Sum], vec![Agg::Sum, Agg::Avg]] {
        let mut w = grid();
        let mut p = model(&w, "ByStore", &[0, 1], &[], &[2]);
        let o = &mut p.options;
        o.report_layout = ReportLayout::Tabular;
        o.subtotal_pos = SubtotalPos::Bottom;
        o.preserve_formatting = true;
        o.row_ext[0].show_subtotal = true;
        o.row_ext[0].subtotal_mode = SubtotalMode::Custom(aggs.clone());
        fill_model(&mut w, &mut p);
        p.last_meta.record_written_styles(w.sheet(1));
        let mut affected = vec![];
        for (i, k) in p.last_meta.row_kinds.iter().enumerate() {
            if !matches!(k, PivotRowKind::Subtotal(_)) {
                continue;
            }
            let r = i as u32;
            let c = p.rect.3;
            let agg = p.last_meta.row_subtotal_agg[i];
            let fmt = if agg == Some(Agg::Avg) { "0.00" } else { "0" };
            let sid = w.styles.intern(CellStyle {
                format: fmt.into(),
                ..Default::default()
            });
            w.sheet_mut(1).set_style(r, c, sid);
            affected.push((r, c));
        }
        p.snapshot_user_style_overrides(w.sheet(1), &w.styles);
        let snapshots = p.options.cell_style_overrides.len();
        let formats = |w: &Workbook| {
            affected
                .iter()
                .map(|&(r, c)| w.styles.get(w.sheet(1).style_of(r, c)).format.clone())
                .collect::<Vec<_>>()
        };
        let before = formats(&w);
        fill_model(&mut w, &mut p);
        assert_eq!(affected.len(), aggs.len() * 2);
        assert_eq!(snapshots, affected.len());
        assert_eq!(formats(&w), before);
        w.pivots.push(p);
        let opened = reload(&w, (aggs.len() == 2).then_some("1415-styles"));
        assert_eq!(formats(&opened), before);
    }
}
