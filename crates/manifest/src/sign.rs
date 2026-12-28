use crate::Error;
use base64::{engine::general_purpose::STANDARD, Engine};
use ed25519_dalek::{Signature, VerifyingKey};
use sha2::{Digest, Sha256};

pub const SIGN_PREFIX: &[u8] = b"homectl-manifest-1\n";

const EMBEDDED: Option<&str> = option_env!("HOMECTL_SIGN_PUBKEY");
// Опечатка в переменной должна ломать сборку, а не давать агента, который молча всё отвергает.
const _: () = assert!(
    match EMBEDDED {
        Some(k) => k.is_empty() || k.len() == 44,
        None => true,
    },
    "HOMECTL_SIGN_PUBKEY: нужен base64 от 32 байт"
);

/// Ключ, вшитый при сборке из `HOMECTL_SIGN_PUBKEY`.
pub fn embedded_key() -> Option<[u8; 32]> {
    let bytes = STANDARD.decode(EMBEDDED?).ok()?;
    bytes.try_into().ok()
}

/// Проверка вшитым ключом. Сборка без ключа отвергает любую подпись.
pub fn verify_signature(manifest: &[u8], signature_b64: &str) -> Result<(), Error> {
    verify_signature_with(
        &embedded_key().ok_or(Error::NoKey)?,
        manifest,
        signature_b64,
    )
}

pub fn verify_signature_with(
    key: &[u8; 32],
    manifest: &[u8],
    signature_b64: &str,
) -> Result<(), Error> {
    if manifest.len() > crate::MAX_MANIFEST || signature_b64.len() > 128 {
        return Err(Error::BadSignature);
    }
    let bad = |_| Error::BadSignature;
    let raw = STANDARD
        .decode(signature_b64.trim_ascii())
        .map_err(|_| Error::BadSignature)?;
    let signature = Signature::from_slice(&raw).map_err(bad)?;
    let key = VerifyingKey::from_bytes(key).map_err(bad)?;
    // Строгая проверка отвергает и ключи малого порядка: под ними подходит чужая подпись.
    key.verify_strict(&message(manifest), &signature)
        .map_err(bad)
}

fn message(manifest: &[u8]) -> Vec<u8> {
    [SIGN_PREFIX, manifest].concat()
}

pub fn sha256_hex(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    bytes
        .iter()
        .flat_map(|b| [b >> 4, b & 15])
        .map(|n| DIGITS[n as usize] as char)
        .collect()
}

#[cfg(any(test, feature = "sign"))]
pub fn sign(secret: &[u8; 32], manifest: &[u8]) -> String {
    use ed25519_dalek::Signer;
    let key = ed25519_dalek::SigningKey::from_bytes(secret);
    STANDARD.encode(key.sign(&message(manifest)).to_bytes())
}

#[cfg(any(test, feature = "sign"))]
pub fn public_key(secret: &[u8; 32]) -> [u8; 32] {
    ed25519_dalek::SigningKey::from_bytes(secret)
        .verifying_key()
        .to_bytes()
}
