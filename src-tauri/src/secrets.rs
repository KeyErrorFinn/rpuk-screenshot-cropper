//! The Gyazo token is protected with Windows DPAPI, so only this Windows user can read it.

use crate::error::{AppError, Result};
use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use serde_json::Value;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{LocalFree, HLOCAL};
use windows::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};

fn blob(bytes: &[u8]) -> CRYPT_INTEGER_BLOB {
    CRYPT_INTEGER_BLOB {
        cbData: bytes.len() as u32,
        pbData: bytes.as_ptr().cast_mut(),
    }
}

/// Copies the result of a DPAPI call and frees Windows' own copy.
///
/// # Safety
/// `output` must come from a successful DPAPI call and must not be used afterwards.
unsafe fn take(output: CRYPT_INTEGER_BLOB) -> Vec<u8> {
    let bytes = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
    LocalFree(Some(HLOCAL(output.pbData.cast())));
    bytes
}

fn dpapi_protect(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: the input is only read, and `output` is filled in by Windows and taken once.
    unsafe {
        CryptProtectData(
            &blob(bytes),
            PCWSTR::null(),
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
        .map_err(|_| AppError::from("Windows could not protect the access token"))?;
        Ok(take(output))
    }
}

fn dpapi_unprotect(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: as above.
    unsafe {
        CryptUnprotectData(
            &blob(bytes),
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
        .map_err(|_| unreadable())?;
        Ok(take(output))
    }
}

fn unreadable() -> AppError {
    "The saved access token could not be read".into()
}

pub fn protect(secret: &str) -> Result<String> {
    Ok(STANDARD.encode(dpapi_protect(secret.as_bytes())?))
}

pub fn unprotect(saved: &str) -> Result<String> {
    let bytes = STANDARD.decode(saved).map_err(|_| unreadable())?;
    String::from_utf8(dpapi_unprotect(&bytes)?).map_err(|_| unreadable())
}

/// Decrypts `v10`, a 12-byte nonce, and AES-256-GCM data with its tag.
fn decrypt_v10(encrypted: &[u8], key: &[u8]) -> Result<String> {
    let body = encrypted.strip_prefix(b"v10").ok_or_else(unreadable)?;
    if body.len() < 12 + 16 {
        return Err(unreadable());
    }
    let (nonce, data) = body.split_at(12);
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| unreadable())?;
    let plain = cipher
        .decrypt(Nonce::from_slice(nonce), data)
        .map_err(|_| unreadable())?;
    String::from_utf8(plain).map_err(|_| unreadable())
}

/// Reads a token saved by Electron's `safeStorage`. Its key is in the old app's `Local State` file.
pub fn decrypt_electron(saved: &str, local_state: &str) -> Result<String> {
    let encrypted = STANDARD.decode(saved).map_err(|_| unreadable())?;
    if !encrypted.starts_with(b"v10") {
        return String::from_utf8(dpapi_unprotect(&encrypted)?).map_err(|_| unreadable());
    }
    let state: Value = serde_json::from_str(local_state).map_err(|_| unreadable())?;
    let key = state["os_crypt"]["encrypted_key"]
        .as_str()
        .ok_or_else(unreadable)?;
    let key = STANDARD.decode(key).map_err(|_| unreadable())?;
    let key = dpapi_unprotect(key.strip_prefix(b"DPAPI").ok_or_else(unreadable)?)?;
    decrypt_v10(&encrypted, &key)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use serde_json::json;

    /// A token and `Local State` in the form Electron saves them.
    pub fn electron_secret(token: &str) -> (String, String) {
        let key = [7_u8; 32];
        let nonce = [9_u8; 12];
        let data = Aes256Gcm::new_from_slice(&key)
            .unwrap()
            .encrypt(Nonce::from_slice(&nonce), token.as_bytes())
            .unwrap();
        let saved = STANDARD.encode([b"v10".as_slice(), &nonce, &data].concat());
        let key = STANDARD.encode([b"DPAPI".as_slice(), &dpapi_protect(&key).unwrap()].concat());
        (
            saved,
            json!({ "os_crypt": { "encrypted_key": key } }).to_string(),
        )
    }

    #[test]
    fn a_protected_token_can_be_read_back_and_is_not_plain() {
        let saved = protect("tökén").unwrap();
        assert_eq!(unprotect(&saved).unwrap(), "tökén");
        assert!(!String::from_utf8_lossy(&STANDARD.decode(&saved).unwrap()).contains("tökén"));
        assert!(unprotect("bm90IGEgdG9rZW4=").is_err());
        assert!(unprotect("%%").is_err());
    }

    #[test]
    fn reads_the_format_electron_used() {
        let (saved, state) = electron_secret("tökén");
        assert_eq!(decrypt_electron(&saved, &state).unwrap(), "tökén");
        assert!(decrypt_electron(&saved, "{}").is_err());
        assert!(decrypt_electron("djEw", &state).is_err());
        let (other, _) = electron_secret("x");
        assert!(decrypt_electron(&format!("{}AAAA", &other[..other.len() - 4]), &state).is_err());
    }
}
