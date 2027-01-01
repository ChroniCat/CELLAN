#![cfg(test)]
use super::*;

#[test]
fn m5p2d_642_both_handshake_frames_require_explicit_pivot_wire_versions() {
    for tag in ["Hello", "Welcome"] {
        for (generation, version, expected) in [
            (14, Some(1u16), false),
            (15, None, false),
            (15, Some(0), false),
            (15, Some(1), true),
            (15, Some(2), true),
            (15, Some(9), true),
        ] {
            let mut raw = serde_json::json!({"t":tag,"site":2,"doc":"book","name":"guest","peers":[],"proof":"p","protocol_gen":generation,"pivot_sync":true});
            if let Some(v) = version {
                raw["pivot_wire_version"] = v.into();
            }
            let mut versions = HandshakeVersions::default();
            let msg = versions.decode(&serde_json::to_vec(&raw).unwrap()).unwrap();
            let base = msg.effective_capabilities().unwrap();
            assert!(base.pivot_sync);
            assert!(!base.supports_pivot_dynamic());
            let caps = base.with_handshake_versions(versions);
            assert_eq!(caps.supports_pivot_dynamic(), expected);
            let response = caps.handshake_versions().encode(&msg).unwrap();
            assert!(response.starts_with(r#"{"t":"#));
            assert!(decode_msg_json_bounded(response.as_bytes()).is_some());
            let parsed = serde_json::from_str::<serde_json::Value>(&response).unwrap();
            assert_eq!(
                parsed.get("pivot_wire_version").and_then(|v| v.as_u64()),
                expected.then(|| u64::from(version.unwrap().min(PIVOT_WIRE_VERSION)))
            );
            let encoded = HandshakeVersions::CURRENT.encode(&msg).unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&encoded).unwrap()["pivot_wire_version"],
                PIVOT_WIRE_VERSION
            );
            raw["pivot_wire_version"] = true.into();
            assert!(
                versions
                    .decode(&serde_json::to_vec(&raw).unwrap())
                    .is_none()
            );
            raw["pivot_wire_version"] = 65536.into();
            assert!(
                versions
                    .decode(&serde_json::to_vec(&raw).unwrap())
                    .is_none()
            );
        }
    }
}
