#![cfg(test)]

use std::path::Path;

#[test]
fn standalone_biff_matrix_registers_both_provider_contracts() {
    let gate = include_str!("../../../scripts/biff8_m4_gate.ps1");
    let explicit = gate
        .find("$env:CELLAN_BIFF8_PROVIDER = 'office'")
        .expect("COM provider selection");
    assert_eq!(gate.matches("'office-provider-comparison'").count(), 2);
    let native = gate
        .find("live::m4_live_wps_and_excel_release_matrix")
        .unwrap();
    let com = gate
        .find("live::m4_live_office_com_assisted_boundary")
        .unwrap();
    assert!(native < explicit && explicit < com);
    assert!(gate[com..].contains("genuine_excel_wps_roundtrip_general_edit_and_source_conflict"));
    assert!(gate[com..].contains("Env:CELLAN_BIFF8_PROVIDER"));
}

#[test]
fn native_metadata_open_has_a_relocatable_biff_source() {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/office-compat/metadata.xls");
    let (wb, diag) = crate::xlsx::load_diag(&path).unwrap();
    assert!(wb.biff8_source.is_some() && wb.office_source.is_none());
    assert!(diag.biff8_relocatable);
    assert!(crate::xlsx::is_biff8_seamless_open(&wb, &diag));
    let pf = crate::office_compat::preflight_biff(&path)
        .unwrap()
        .unwrap();
    assert!(pf.can_use_office_directly() && !pf.has_vba && pf.biff8_relocatable);
}
