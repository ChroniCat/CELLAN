#![cfg(test)]

#[test]
fn insert_field_and_item_quote_numeric_tokens() {
    let _env = crate::test_env::TestEnv::new("m4x17-calc-input");
    let mut formula = "=Sales*".to_owned();
    super::append_formula_token(&mut formula, "2");
    assert_eq!(formula, "=Sales*'2'");
    let mut formula = "=East*".to_owned();
    super::append_item_token(&mut formula, "Region", "2", &Default::default());
    assert_eq!(formula, "=East*'2'");
    let mut formula = "=East*".to_owned();
    super::append_item_token(&mut formula, "Region", "2", &["2".to_owned()].into());
    assert_eq!(formula, "=East*Region[2]");
}
