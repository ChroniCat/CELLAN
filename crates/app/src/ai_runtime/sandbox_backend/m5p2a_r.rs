#![cfg(test)]

use super::*;
fn qv_slice_spec() -> SliceSpec {
    SliceSpec {
        total: 2,
        batch_size: 1,
        mode: SliceMode::Workbook,
        unit: Some("rows".into()),
        bytes_per_item: 0,
    }
}
#[test]
fn m5p2a_909_slice_arguments_are_code_identifiers() {
    let _env = crate::test_env::TestEnv::new("qv-slice-check");
    for (tag, code) in [
        ("read", "values = [batch_start, batch_end]"),
        ("word", "print('batch_start batch_end')\nvalues=[0,1]"),
        ("hash", "values = ['#',batch_start,batch_end]"),
        ("write", "batch_start=0\nbatch_end=1\nvalues=[0,1]"),
        ("comment", "values=[0,1] # batch_start batch_end"),
    ] {
        assert!(standalone_monty_preflight(code).is_ok());
        assert_eq!(
            ValidatedSliceSpec::validate(&qv_slice_spec(), code, &[], None, false).is_ok(),
            matches!(tag, "read" | "hash"),
            "{tag}"
        );
    }
}
