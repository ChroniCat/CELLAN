#![cfg(test)]
use super::*;

#[test]
fn m5p2d_850_raw_provider_integer_overflow_must_be_refused_before_rounding() {
    let _env = crate::test_env::TestEnv::new("raw-provider-id");
    for id in [
        "18446744073709551616",
        "18446744073709551617",
        "-9223372036854775809",
        "9007199254740993",
        "18446744073709551615",
        r#""18446744073709551617""#,
        "2.1e20",
    ] {
        let invalid =
            id.starts_with("1844674407370955161") && !id.ends_with('5') || id.starts_with('-');
        let arguments = format!(r#"{{"edits":[{{"cell":"A1","value":{id}}}]}}"#);
        let mut responses = ResponsesStreamAssembler::new();
        responses.calls.insert(
            0,
            ResponsesCallBuf {
                name: "set_cells".into(),
                arguments: arguments.clone(),
                ..Default::default()
            },
        );
        let mut chat = ChatStreamAssembler::new(true);
        chat.native_calls.insert(
            0,
            ChatFunctionDelta {
                name: "set_cells".into(),
                arguments: arguments.clone(),
                ..Default::default()
            },
        );
        for (calls, errors) in [responses.finalize_calls(), chat.collect_calls()] {
            assert_eq!(calls.is_empty(), invalid, "id={id}");
            assert_eq!(!errors.is_empty(), invalid, "id={id}");
        }
        let tagged = format!(r#"{{"name":"set_cells","arguments":{arguments}}}"#);
        assert_eq!(parse_tagged_call(&tagged).is_err(), invalid, "id={id}");
    }
}
