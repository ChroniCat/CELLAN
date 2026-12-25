//! Pure-Rust NIST P-256 (secp256r1) ECDSA key generation, signing, and verification.
//!
//! Wire & storage format (100% binary-compatible with legacy Windows CNG `ECCPUBLICBLOB` /
//! `ECCPRIVATEBLOB` payloads and IEEE P1363 raw `r || s` signatures):
//! - Public key: 64 bytes `X(32 BE) || Y(32 BE)` (uncompressed SEC1 without leading `0x04`).
//! - Private key blob: 96 bytes `X(32 BE) || Y(32 BE) || d(32 BE)`.
//! - Signature: 64 bytes `r(32 BE) || s(32 BE)` over a 32-byte SHA-256 prehash digest.
//!
//! `p256::NistP256` sets `NORMALIZE_S = false`, so both low-S and high-S signatures produced
//! by Windows CNG / PowerShell `ECDsaCng` verify seamlessly across all platforms, while newly
//! produced signatures use deterministic RFC 6979 nonces.

use anyhow::{bail, Context, Result};
use p256::ecdsa::signature::hazmat::{PrehashSigner, PrehashVerifier};
use p256::ecdsa::{Signature, SigningKey, VerifyingKey};
use p256::elliptic_curve::Generate;
use std::collections::HashMap;

fn signing_key_from_blob(priv_blob: &[u8; 96]) -> Result<SigningKey> {
    let signing_key =
        SigningKey::from_slice(&priv_blob[64..96]).context("ECDSA P-256 私钥标量无效")?;
    let uncompressed = signing_key.verifying_key().to_sec1_point(false);
    let bytes = uncompressed.as_bytes();
    if bytes.len() != 65 || bytes[0] != 0x04 {
        bail!("ECDSA P-256 公钥编码异常");
    }
    if bytes[1..65] != priv_blob[0..64] {
        bail!("ECDSA P-256 私钥块中的公钥坐标与私钥标量不匹配");
    }
    Ok(signing_key)
}

fn verifying_key_from_xy(pubkey_xy: &[u8; 64]) -> Option<VerifyingKey> {
    let mut sec1 = [0u8; 65];
    sec1[0] = 0x04;
    sec1[1..65].copy_from_slice(pubkey_xy);
    VerifyingKey::from_sec1_bytes(&sec1).ok()
}

/// Generate a fresh ECDSA P-256 keypair in `X(32) || Y(32) || d(32)` layout.
pub fn generate_keypair_blob() -> Result<[u8; 96]> {
    let signing_key = SigningKey::generate();
    let uncompressed = signing_key.verifying_key().to_sec1_point(false);
    let pub_bytes = uncompressed.as_bytes();
    if pub_bytes.len() != 65 || pub_bytes[0] != 0x04 {
        bail!("生成 ECDSA P-256 公钥点编码异常");
    }
    let mut out = [0u8; 96];
    out[0..64].copy_from_slice(&pub_bytes[1..65]);
    let scalar_bytes = signing_key.to_bytes();
    out[64..96].copy_from_slice(scalar_bytes.as_slice());
    Ok(out)
}

/// Sign a 32-byte SHA-256 digest with a 96-byte `X || Y || d` private key blob,
/// returning a 64-byte raw `r || s` signature.
pub fn sign_prehash(priv_blob: &[u8; 96], digest: &[u8; 32]) -> Result<[u8; 64]> {
    let signing_key = signing_key_from_blob(priv_blob)?;
    let sig: Signature = signing_key
        .sign_prehash(digest)
        .map_err(|_| anyhow::anyhow!("ECDSA P-256 签名失败"))?;
    let mut out = [0u8; 64];
    out.copy_from_slice(sig.to_bytes().as_slice());
    Ok(out)
}

/// Verify a 64-byte raw `r || s` signature over a 32-byte SHA-256 digest using a
/// 64-byte uncompressed `X || Y` public key.
pub fn verify_prehash(pubkey_xy: &[u8; 64], digest: &[u8; 32], sig_rs: &[u8; 64]) -> bool {
    let Some(vk) = verifying_key_from_xy(pubkey_xy) else {
        return false;
    };
    let Ok(sig) = Signature::from_slice(sig_rs) else {
        return false;
    };
    vk.verify_prehash(digest, &sig).is_ok()
}

/// Reusable ECDSA P-256 verifier caching validated [`VerifyingKey`] instances by `X || Y`.
#[derive(Default)]
pub struct BatchVerifier {
    keys: HashMap<[u8; 64], Option<VerifyingKey>>,
}

impl BatchVerifier {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn verify_prehash(
        &mut self,
        pubkey_xy: &[u8; 64],
        digest: &[u8; 32],
        sig_rs: &[u8; 64],
    ) -> bool {
        let vk = self
            .keys
            .entry(*pubkey_xy)
            .or_insert_with(|| verifying_key_from_xy(pubkey_xy));
        let Some(vk) = vk.as_ref() else {
            return false;
        };
        let Ok(sig) = Signature::from_slice(sig_rs) else {
            return false;
        };
        vk.verify_prehash(digest, &sig).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::Scalar;
    use p256::elliptic_curve::scalar::IsHigh;
    use sha2::{Digest, Sha256};

    fn hex_to_bytes<const N: usize>(s: &str) -> [u8; N] {
        assert_eq!(s.len(), N * 2);
        let mut out = [0u8; N];
        for i in 0..N {
            out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).unwrap();
        }
        out
    }

    #[test]
    fn rfc6979_known_answer_vector_matches_exact_bytes() {
        // RFC 6979 Appendix A.2.5 (NIST P-256, SHA-256, message = "sample")
        let d = hex_to_bytes::<32>(
            "c9afa9d845ba75166b5c215767b1d6934e50c3db36e89b127b8a622b120f6721",
        );
        let ux = hex_to_bytes::<32>(
            "60fed4ba255a9d31c961eb74c6356d68c049b8923b61fa6ce669622e60f29fb6",
        );
        let uy = hex_to_bytes::<32>(
            "7903fe1008b8bc99a41ae9e95628bc64f2f1b20c2d7e9f5177a3c294d4462299",
        );
        let expected_sig = hex_to_bytes::<64>(
            "efd48b2aacb6a8fd1140dd9cd45e81d69d2c877b56aaf991c34d0ea84eaf3716\
             f7cb1c942d657c41d436c7a1b6e29f65f3e900dbb9aff4064dc4ab2f843acda8",
        );

        let mut priv_blob = [0u8; 96];
        priv_blob[0..32].copy_from_slice(&ux);
        priv_blob[32..64].copy_from_slice(&uy);
        priv_blob[64..96].copy_from_slice(&d);

        let digest: [u8; 32] = Sha256::digest(b"sample").into();
        let sig = sign_prehash(&priv_blob, &digest).expect("RFC 6979 sign");
        assert_eq!(sig, expected_sig);

        let mut pub_xy = [0u8; 64];
        pub_xy.copy_from_slice(&priv_blob[0..64]);
        assert!(verify_prehash(&pub_xy, &digest, &sig));

        let mut bad_digest = digest;
        bad_digest[0] ^= 0x01;
        assert!(!verify_prehash(&pub_xy, &bad_digest, &sig));

        let mut bad_sig = sig;
        bad_sig[63] ^= 0x80;
        assert!(!verify_prehash(&pub_xy, &digest, &bad_sig));
    }

    #[test]
    fn verifier_accepts_both_low_s_and_high_s_signatures() {
        // Legacy Windows CNG signatures are randomized and ~50% have high-S (> n/2).
        // Flipping `s` to `n - s` guarantees we cover both low-S and high-S forms.
        let blob = generate_keypair_blob().expect("keygen");
        let pub_xy: [u8; 64] = blob[0..64].try_into().unwrap();
        let digest: [u8; 32] = Sha256::digest(b"high-s-compat-check").into();
        let orig_bytes = sign_prehash(&blob, &digest).expect("sign");
        let orig_sig = Signature::from_slice(&orig_bytes).expect("parse sig");
        let (r, s) = orig_sig.split_scalars();
        let neg_s: Scalar = -(*s.as_ref());
        let flipped_sig = Signature::from_scalars(r, neg_s).expect("flipped sig");
        let flipped_bytes: [u8; 64] = flipped_sig.to_bytes().as_slice().try_into().unwrap();

        let orig_high: bool = s.is_high().into();
        let flipped_high: bool = neg_s.is_high().into();
        assert_ne!(orig_high, flipped_high, "negating s must flip low-S/high-S");

        assert!(verify_prehash(&pub_xy, &digest, &orig_bytes));
        assert!(verify_prehash(&pub_xy, &digest, &flipped_bytes));

        let mut batch = BatchVerifier::new();
        assert!(batch.verify_prehash(&pub_xy, &digest, &orig_bytes));
        assert!(batch.verify_prehash(&pub_xy, &digest, &flipped_bytes));
    }

    #[test]
    fn malformed_keys_and_signatures_fail_closed() {
        let blob = generate_keypair_blob().expect("keygen");
        let pub_xy: [u8; 64] = blob[0..64].try_into().unwrap();
        let digest: [u8; 32] = Sha256::digest(b"fail-closed").into();
        let valid_sig = sign_prehash(&blob, &digest).expect("sign");

        // Corrupted pubkey prefix in priv_blob must be rejected at sign time
        let mut mismatched = blob;
        mismatched[0] ^= 0x01;
        assert!(sign_prehash(&mismatched, &digest).is_err());

        // Zero private scalar must be rejected
        let mut zero_scalar = blob;
        zero_scalar[64..96].fill(0);
        assert!(sign_prehash(&zero_scalar, &digest).is_err());

        // Zero / off-curve pubkey must fail verify
        assert!(!verify_prehash(&[0u8; 64], &digest, &valid_sig));
        let mut off_curve = pub_xy;
        off_curve[63] ^= 0x01;
        assert!(!verify_prehash(&off_curve, &digest, &valid_sig));

        // Zero r or zero s must fail verify
        let mut zero_r = valid_sig;
        zero_r[0..32].fill(0);
        assert!(!verify_prehash(&pub_xy, &digest, &zero_r));
        let mut zero_s = valid_sig;
        zero_s[32..64].fill(0);
        assert!(!verify_prehash(&pub_xy, &digest, &zero_s));

        // BatchVerifier caches invalid pubkeys safely without panicking or false-passing
        let mut batch = BatchVerifier::new();
        assert!(!batch.verify_prehash(&off_curve, &digest, &valid_sig));
        assert!(!batch.verify_prehash(&off_curve, &digest, &valid_sig));
        assert!(batch.verify_prehash(&pub_xy, &digest, &valid_sig));
        assert!(!batch.verify_prehash(&pub_xy, &digest, &zero_s));
    }

    #[cfg(windows)]
    #[test]
    fn bidirectional_interoperability_with_windows_cng_bcrypt() {
        use core::ffi::c_void;

        type NtStatus = i32;
        type AlgHandle = *mut c_void;
        type KeyHandle = *mut c_void;

        const BCRYPT_ECDSA_PUBLIC_P256_MAGIC: u32 = 0x3153_4345; // "ECS1"
        const BCRYPT_ECDSA_PRIVATE_P256_MAGIC: u32 = 0x3253_4345; // "ECS2"

        #[link(name = "bcrypt")]
        unsafe extern "system" {
            fn BCryptOpenAlgorithmProvider(
                ph_algorithm: *mut AlgHandle,
                psz_alg_id: *const u16,
                psz_implementation: *const u16,
                dw_flags: u32,
            ) -> NtStatus;
            fn BCryptCloseAlgorithmProvider(h_algorithm: AlgHandle, dw_flags: u32) -> NtStatus;
            fn BCryptGenerateKeyPair(
                h_algorithm: AlgHandle,
                ph_key: *mut KeyHandle,
                dw_length: u32,
                dw_flags: u32,
            ) -> NtStatus;
            fn BCryptFinalizeKeyPair(h_key: KeyHandle, dw_flags: u32) -> NtStatus;
            fn BCryptExportKey(
                h_key: KeyHandle,
                h_export_key: KeyHandle,
                psz_blob_type: *const u16,
                pb_output: *mut u8,
                cb_output: u32,
                pcb_result: *mut u32,
                dw_flags: u32,
            ) -> NtStatus;
            fn BCryptImportKeyPair(
                h_algorithm: AlgHandle,
                h_import_key: KeyHandle,
                psz_blob_type: *const u16,
                ph_key: *mut KeyHandle,
                pb_input: *const u8,
                cb_input: u32,
                dw_flags: u32,
            ) -> NtStatus;
            fn BCryptDestroyKey(h_key: KeyHandle) -> NtStatus;
            fn BCryptSignHash(
                h_key: KeyHandle,
                p_padding_info: *const c_void,
                pb_input: *const u8,
                cb_input: u32,
                pb_output: *mut u8,
                cb_output: u32,
                pcb_result: *mut u32,
                dw_flags: u32,
            ) -> NtStatus;
            fn BCryptVerifySignature(
                h_key: KeyHandle,
                p_padding_info: *const c_void,
                pb_hash: *const u8,
                cb_hash: u32,
                pb_signature: *const u8,
                cb_signature: u32,
                dw_flags: u32,
            ) -> NtStatus;
        }

        fn wide_z(s: &str) -> Vec<u16> {
            s.encode_utf16().chain(core::iter::once(0)).collect()
        }

        let alg_name = wide_z("ECDSA_P256");
        let priv_type = wide_z("ECCPRIVATEBLOB");
        let pub_type = wide_z("ECCPUBLICBLOB");

        let mut alg: AlgHandle = core::ptr::null_mut();
        assert_eq!(
            unsafe {
                BCryptOpenAlgorithmProvider(&mut alg, alg_name.as_ptr(), core::ptr::null(), 0)
            },
            0
        );

        // Direction A: Windows CNG keygen + CNG sign -> pure-Rust p256 verify + import + sign
        let mut cng_key: KeyHandle = core::ptr::null_mut();
        assert_eq!(unsafe { BCryptGenerateKeyPair(alg, &mut cng_key, 256, 0) }, 0);
        assert_eq!(unsafe { BCryptFinalizeKeyPair(cng_key, 0) }, 0);

        let mut cng_priv_buf = [0u8; 104];
        let mut got = 0u32;
        assert_eq!(
            unsafe {
                BCryptExportKey(
                    cng_key,
                    core::ptr::null_mut(),
                    priv_type.as_ptr(),
                    cng_priv_buf.as_mut_ptr(),
                    cng_priv_buf.len() as u32,
                    &mut got,
                    0,
                )
            },
            0
        );
        assert_eq!(got, 104);
        let cng_priv_blob: [u8; 96] = cng_priv_buf[8..104].try_into().unwrap();
        let cng_pub_xy: [u8; 64] = cng_priv_blob[0..64].try_into().unwrap();

        let mut saw_low_s = false;
        let mut saw_high_s = false;
        let mut batch = BatchVerifier::new();
        for i in 0u32..32 {
            let digest: [u8; 32] = Sha256::digest(format!("cng-to-rust-{i}")).into();
            let mut sig = [0u8; 64];
            let mut sig_len = 0u32;
            assert_eq!(
                unsafe {
                    BCryptSignHash(
                        cng_key,
                        core::ptr::null(),
                        digest.as_ptr(),
                        32,
                        sig.as_mut_ptr(),
                        64,
                        &mut sig_len,
                        0,
                    )
                },
                0
            );
            assert_eq!(sig_len, 64);
            let parsed = Signature::from_slice(&sig).expect("parse CNG sig");
            let (_, s) = parsed.split_scalars();
            if bool::from(s.is_high()) {
                saw_high_s = true;
            } else {
                saw_low_s = true;
            }
            assert!(verify_prehash(&cng_pub_xy, &digest, &sig));
            assert!(batch.verify_prehash(&cng_pub_xy, &digest, &sig));

            // Re-sign with pure Rust using the CNG-exported 96-byte blob and verify in CNG
            let rust_sig = sign_prehash(&cng_priv_blob, &digest).expect("sign using CNG blob");
            assert!(verify_prehash(&cng_pub_xy, &digest, &rust_sig));
            assert_eq!(
                unsafe {
                    BCryptVerifySignature(
                        cng_key,
                        core::ptr::null(),
                        digest.as_ptr(),
                        32,
                        rust_sig.as_ptr(),
                        64,
                        0,
                    )
                },
                0
            );
        }
        assert!(
            saw_low_s && saw_high_s,
            "32 randomized CNG signatures should exercise both low-S and high-S"
        );
        unsafe {
            let _ = BCryptDestroyKey(cng_key);
        }

        // Direction B: pure-Rust keygen + sign -> Windows CNG import (public & private) + verify
        let rust_blob = generate_keypair_blob().expect("rust keygen");
        let mut pub_raw = [0u8; 72];
        pub_raw[0..4].copy_from_slice(&BCRYPT_ECDSA_PUBLIC_P256_MAGIC.to_le_bytes());
        pub_raw[4..8].copy_from_slice(&32u32.to_le_bytes());
        pub_raw[8..72].copy_from_slice(&rust_blob[0..64]);

        let mut imported_pub: KeyHandle = core::ptr::null_mut();
        assert_eq!(
            unsafe {
                BCryptImportKeyPair(
                    alg,
                    core::ptr::null_mut(),
                    pub_type.as_ptr(),
                    &mut imported_pub,
                    pub_raw.as_ptr(),
                    72,
                    0,
                )
            },
            0
        );

        let mut priv_raw = [0u8; 104];
        priv_raw[0..4].copy_from_slice(&BCRYPT_ECDSA_PRIVATE_P256_MAGIC.to_le_bytes());
        priv_raw[4..8].copy_from_slice(&32u32.to_le_bytes());
        priv_raw[8..104].copy_from_slice(&rust_blob);

        let mut imported_priv: KeyHandle = core::ptr::null_mut();
        assert_eq!(
            unsafe {
                BCryptImportKeyPair(
                    alg,
                    core::ptr::null_mut(),
                    priv_type.as_ptr(),
                    &mut imported_priv,
                    priv_raw.as_ptr(),
                    104,
                    0,
                )
            },
            0
        );

        for i in 0u32..8 {
            let digest: [u8; 32] = Sha256::digest(format!("rust-to-cng-{i}")).into();
            let sig = sign_prehash(&rust_blob, &digest).expect("rust sign");
            assert_eq!(
                unsafe {
                    BCryptVerifySignature(
                        imported_pub,
                        core::ptr::null(),
                        digest.as_ptr(),
                        32,
                        sig.as_ptr(),
                        64,
                        0,
                    )
                },
                0
            );
            assert_eq!(
                unsafe {
                    BCryptVerifySignature(
                        imported_priv,
                        core::ptr::null(),
                        digest.as_ptr(),
                        32,
                        sig.as_ptr(),
                        64,
                        0,
                    )
                },
                0
            );
        }

        unsafe {
            let _ = BCryptDestroyKey(imported_priv);
            let _ = BCryptDestroyKey(imported_pub);
            let _ = BCryptCloseAlgorithmProvider(alg, 0);
        }
    }
}
