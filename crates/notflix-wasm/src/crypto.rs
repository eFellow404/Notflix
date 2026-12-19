//! Post-quantum hybrid KEM (`ML-KEM-1024 + X25519`) and Argon2id split-KDF WASM exports.

use argon2::{Algorithm, Argon2, Params, Version};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use hkdf::Hkdf;
use ml_kem::array::Array;
use ml_kem::kem::{Decapsulate, DecapsulationKey, Encapsulate, EncapsulationKey};
use ml_kem::{Encoded, EncodedSizeUser, KemCore, MlKem1024, MlKem1024Params};
use rand_core::{OsRng, RngCore};
use serde::Serialize;
use sha2::Sha512;
use wasm_bindgen::prelude::*;
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::Zeroize;

pub(crate) const BUNDLE_VERSION: u8 = 0x01;
pub(crate) const MLKEM_EK_LEN: usize = 1568;
const MLKEM_DK_LEN: usize = 3168;
const MLKEM_CT_LEN: usize = 1568;
const X25519_KEY_LEN: usize = 32;
const USER_STATE_KEY_LEN: usize = 32;
pub(crate) const SHARED_SECRET_LEN: usize = 32;

pub(crate) const PUBLIC_BUNDLE_LEN: usize = 1 + MLKEM_EK_LEN + X25519_KEY_LEN; // 1601
pub(crate) const PRIVATE_BUNDLE_LEN: usize = 1 + MLKEM_DK_LEN + X25519_KEY_LEN + USER_STATE_KEY_LEN; // 3233
pub(crate) const KEM_CT_BUNDLE_LEN: usize = 1 + MLKEM_CT_LEN + X25519_KEY_LEN; // 1601

const HKDF_INFO_AUTH: &[u8] = b"notflix-auth-v1";
const HKDF_INFO_MASTER: &[u8] = b"notflix-master-v1";
const HKDF_INFO_HYBRID_KEM: &[u8] = b"notflix-hybrid-kem-v1";

#[derive(Serialize)]
struct DerivedPasswordKeys {
    auth_secret: String,
    master_key: String,
}

#[derive(Serialize)]
struct IdentityKeypair {
    pq_public_key: String,
    pq_private_key: String,
}

#[derive(Serialize)]
struct EncapsulationOutput {
    kem_ciphertext: String,
    shared_secret: String,
}

fn is_all_zero(bytes: &[u8]) -> bool {
    let mut acc = 0u8;
    for &b in bytes {
        acc |= b;
    }
    acc == 0
}

fn decode_versioned_bundle(b64: &str, expected_len: usize, label: &str) -> Result<Vec<u8>, String> {
    let mut bytes = URL_SAFE_NO_PAD
        .decode(b64.trim())
        .map_err(|e| format!("invalid base64url {label}: {e}"))?;
    if bytes.len() != expected_len {
        let actual_len = bytes.len();
        bytes.zeroize();
        return Err(format!(
            "invalid {label} length: expected {expected_len}, got {actual_len}"
        ));
    }
    if bytes[0] != BUNDLE_VERSION {
        let ver = bytes[0];
        bytes.zeroize();
        return Err(format!("unsupported {label} version: {ver}"));
    }
    Ok(bytes)
}

pub(crate) fn derive_password_keys_inner(
    password: &str,
    salt_b64: &str,
    m_cost: u32,
    t_cost: u32,
    p_cost: u32,
) -> Result<String, String> {
    let mut salt = URL_SAFE_NO_PAD
        .decode(salt_b64.trim())
        .map_err(|e| format!("invalid base64url salt: {e}"))?;
    if salt.len() < 8 {
        salt.zeroize();
        return Err("salt must be at least 8 bytes".to_string());
    }

    let params = Params::new(m_cost, t_cost, p_cost, Some(32))
        .map_err(|e| format!("invalid Argon2id params: {e}"))?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);

    let mut ikm = [0u8; 32];
    let hash_res = argon2.hash_password_into(password.as_bytes(), &salt, &mut ikm);
    salt.zeroize();
    if let Err(e) = hash_res {
        ikm.zeroize();
        return Err(format!("Argon2id derivation failed: {e}"));
    }

    let hk = Hkdf::<Sha512>::new(None, &ikm);
    ikm.zeroize();

    let mut auth_secret = [0u8; 32];
    let mut master_key = [0u8; 32];
    let expand_ok = hk
        .expand(HKDF_INFO_AUTH, &mut auth_secret)
        .and_then(|()| hk.expand(HKDF_INFO_MASTER, &mut master_key));
    if let Err(e) = expand_ok {
        auth_secret.zeroize();
        master_key.zeroize();
        return Err(format!("HKDF expansion failed: {e}"));
    }

    let out = DerivedPasswordKeys {
        auth_secret: URL_SAFE_NO_PAD.encode(auth_secret),
        master_key: URL_SAFE_NO_PAD.encode(master_key),
    };
    auth_secret.zeroize();
    master_key.zeroize();

    serde_json::to_string(&out).map_err(|e| format!("JSON encode error: {e}"))
}

pub(crate) fn generate_identity_keypair_inner() -> Result<String, String> {
    let (dk, ek) = MlKem1024::generate(&mut OsRng);
    let mut ek_bytes = ek.as_bytes();
    let mut dk_bytes = dk.as_bytes();
    debug_assert_eq!(ek_bytes.len(), MLKEM_EK_LEN);
    debug_assert_eq!(dk_bytes.len(), MLKEM_DK_LEN);

    let x_sk = StaticSecret::random_from_rng(OsRng);
    let x_pk = PublicKey::from(&x_sk);
    let mut x_sk_bytes = x_sk.to_bytes();
    let x_pk_bytes = x_pk.to_bytes();

    let mut user_state_key = [0u8; USER_STATE_KEY_LEN];
    OsRng.fill_bytes(&mut user_state_key);

    let mut pub_bundle = Vec::with_capacity(PUBLIC_BUNDLE_LEN);
    pub_bundle.push(BUNDLE_VERSION);
    pub_bundle.extend_from_slice(&ek_bytes);
    pub_bundle.extend_from_slice(&x_pk_bytes);

    let mut priv_bundle = Vec::with_capacity(PRIVATE_BUNDLE_LEN);
    priv_bundle.push(BUNDLE_VERSION);
    priv_bundle.extend_from_slice(&dk_bytes);
    priv_bundle.extend_from_slice(&x_sk_bytes);
    priv_bundle.extend_from_slice(&user_state_key);

    let out = IdentityKeypair {
        pq_public_key: URL_SAFE_NO_PAD.encode(&pub_bundle),
        pq_private_key: URL_SAFE_NO_PAD.encode(&priv_bundle),
    };

    ek_bytes.as_mut_slice().zeroize();
    dk_bytes.as_mut_slice().zeroize();
    x_sk_bytes.zeroize();
    user_state_key.zeroize();
    priv_bundle.zeroize();

    serde_json::to_string(&out).map_err(|e| format!("JSON encode error: {e}"))
}

fn derive_hybrid_shared_secret(
    mlkem_ss: &[u8],
    x25519_ss: &[u8],
    mlkem_ct: &[u8],
    eph_x25519_pk: &[u8],
) -> Result<[u8; SHARED_SECRET_LEN], String> {
    let mut ikm =
        Vec::with_capacity(mlkem_ss.len() + x25519_ss.len() + mlkem_ct.len() + eph_x25519_pk.len());
    ikm.extend_from_slice(mlkem_ss);
    ikm.extend_from_slice(x25519_ss);
    ikm.extend_from_slice(mlkem_ct);
    ikm.extend_from_slice(eph_x25519_pk);

    let hk = Hkdf::<Sha512>::new(None, &ikm);
    ikm.zeroize();

    let mut shared = [0u8; SHARED_SECRET_LEN];
    if let Err(e) = hk.expand(HKDF_INFO_HYBRID_KEM, &mut shared) {
        shared.zeroize();
        return Err(format!("hybrid HKDF expansion failed: {e}"));
    }
    Ok(shared)
}

pub(crate) fn hybrid_encapsulate_inner(recipient_pub_b64: &str) -> Result<String, String> {
    let pub_bundle = decode_versioned_bundle(recipient_pub_b64, PUBLIC_BUNDLE_LEN, "public key")?;

    let ek_slice = &pub_bundle[1..1 + MLKEM_EK_LEN];
    let ek_encoded = Encoded::<EncapsulationKey<MlKem1024Params>>::try_from(ek_slice)
        .map_err(|_| "invalid ML-KEM-1024 encapsulation key encoding".to_string())?;
    let mlkem_ek = EncapsulationKey::<MlKem1024Params>::from_bytes(&ek_encoded);

    let mut x_pk_arr = [0u8; X25519_KEY_LEN];
    x_pk_arr.copy_from_slice(&pub_bundle[1 + MLKEM_EK_LEN..]);
    let recipient_x_pk = PublicKey::from(x_pk_arr);

    let (mlkem_ct, mut mlkem_ss) = mlkem_ek
        .encapsulate(&mut OsRng)
        .map_err(|_| "ML-KEM-1024 encapsulation failed".to_string())?;

    let eph_sk = StaticSecret::random_from_rng(OsRng);
    let eph_pk = PublicKey::from(&eph_sk);
    let eph_pk_bytes = eph_pk.to_bytes();
    let x_ss = eph_sk.diffie_hellman(&recipient_x_pk);
    let mut x_ss_bytes = *x_ss.as_bytes();
    if is_all_zero(&x_ss_bytes) {
        mlkem_ss.as_mut_slice().zeroize();
        x_ss_bytes.zeroize();
        return Err("rejected low-order X25519 public key".to_string());
    }

    let mut shared_secret =
        derive_hybrid_shared_secret(&mlkem_ss, &x_ss_bytes, &mlkem_ct, &eph_pk_bytes)?;
    mlkem_ss.as_mut_slice().zeroize();
    x_ss_bytes.zeroize();

    let mut ct_bundle = Vec::with_capacity(KEM_CT_BUNDLE_LEN);
    ct_bundle.push(BUNDLE_VERSION);
    ct_bundle.extend_from_slice(&mlkem_ct);
    ct_bundle.extend_from_slice(&eph_pk_bytes);

    let out = EncapsulationOutput {
        kem_ciphertext: URL_SAFE_NO_PAD.encode(&ct_bundle),
        shared_secret: URL_SAFE_NO_PAD.encode(shared_secret),
    };
    shared_secret.zeroize();

    serde_json::to_string(&out).map_err(|e| format!("JSON encode error: {e}"))
}

pub(crate) fn hybrid_decapsulate_inner(
    private_bundle_b64: &str,
    kem_ciphertext_b64: &str,
) -> Result<String, String> {
    let mut priv_bundle =
        decode_versioned_bundle(private_bundle_b64, PRIVATE_BUNDLE_LEN, "private key")?;

    let ct_bundle =
        match decode_versioned_bundle(kem_ciphertext_b64, KEM_CT_BUNDLE_LEN, "ciphertext") {
            Ok(bytes) => bytes,
            Err(e) => {
                priv_bundle.zeroize();
                return Err(e);
            }
        };

    let dk_slice = &priv_bundle[1..1 + MLKEM_DK_LEN];
    let dk_encoded = match Encoded::<DecapsulationKey<MlKem1024Params>>::try_from(dk_slice) {
        Ok(enc) => enc,
        Err(_) => {
            priv_bundle.zeroize();
            return Err("invalid ML-KEM-1024 decapsulation key encoding".to_string());
        }
    };
    let mlkem_dk = DecapsulationKey::<MlKem1024Params>::from_bytes(&dk_encoded);

    let mut x_sk_arr = [0u8; X25519_KEY_LEN];
    x_sk_arr.copy_from_slice(&priv_bundle[1 + MLKEM_DK_LEN..1 + MLKEM_DK_LEN + X25519_KEY_LEN]);
    priv_bundle.zeroize();

    let x_sk = StaticSecret::from(x_sk_arr);
    x_sk_arr.zeroize();

    let ct_slice = &ct_bundle[1..1 + MLKEM_CT_LEN];
    let mlkem_ct = Array::<u8, <MlKem1024 as KemCore>::CiphertextSize>::try_from(ct_slice)
        .map_err(|_| "invalid ML-KEM-1024 ciphertext encoding".to_string())?;
    let mut eph_pk_arr = [0u8; X25519_KEY_LEN];
    eph_pk_arr.copy_from_slice(&ct_bundle[1 + MLKEM_CT_LEN..]);
    let eph_pk = PublicKey::from(eph_pk_arr);

    let mut mlkem_ss = mlkem_dk
        .decapsulate(&mlkem_ct)
        .map_err(|_| "ML-KEM-1024 decapsulation failed".to_string())?;

    let x_ss = x_sk.diffie_hellman(&eph_pk);
    let mut x_ss_bytes = *x_ss.as_bytes();
    if is_all_zero(&x_ss_bytes) {
        mlkem_ss.as_mut_slice().zeroize();
        x_ss_bytes.zeroize();
        return Err("rejected low-order ephemeral X25519 public key".to_string());
    }

    let mut shared_secret =
        derive_hybrid_shared_secret(&mlkem_ss, &x_ss_bytes, ct_slice, &eph_pk_arr)?;
    mlkem_ss.as_mut_slice().zeroize();
    x_ss_bytes.zeroize();

    let encoded = URL_SAFE_NO_PAD.encode(shared_secret);
    shared_secret.zeroize();
    Ok(encoded)
}

/// Derive independent 32-byte `auth_secret` and `master_key` via Argon2id + HKDF-SHA-512.
#[wasm_bindgen]
pub fn derive_password_keys(
    password: &str,
    salt_b64: &str,
    m_cost: u32,
    t_cost: u32,
    p_cost: u32,
) -> Result<String, JsValue> {
    derive_password_keys_inner(password, salt_b64, m_cost, t_cost, p_cost)
        .map_err(|e| JsValue::from_str(&e))
}

/// Generate a versioned hybrid `ML-KEM-1024 + X25519` identity keypair (with random `user_state_key`).
#[wasm_bindgen]
pub fn generate_identity_keypair() -> Result<String, JsValue> {
    generate_identity_keypair_inner().map_err(|e| JsValue::from_str(&e))
}

/// Encapsulate a 32-byte hybrid shared secret to a recipient's versioned public key bundle.
#[wasm_bindgen]
pub fn hybrid_encapsulate(recipient_pub_b64: &str) -> Result<String, JsValue> {
    hybrid_encapsulate_inner(recipient_pub_b64).map_err(|e| JsValue::from_str(&e))
}

/// Decapsulate a 32-byte hybrid shared secret using the recipient's versioned private key bundle.
#[wasm_bindgen]
pub fn hybrid_decapsulate(
    private_bundle_b64: &str,
    kem_ciphertext_b64: &str,
) -> Result<String, JsValue> {
    hybrid_decapsulate_inner(private_bundle_b64, kem_ciphertext_b64)
        .map_err(|e| JsValue::from_str(&e))
}
