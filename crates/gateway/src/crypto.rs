//! osu! score payload decryption (Rijndael-256 CBC with PKCS#7 padding).
//!
//! The osu! stable client encrypts the submitted score payload with a key
//! derived from its version string:
//!
//! ```text
//! key = "osu!-scoreburgr---------" + osuver
//! ```
//!
//! The block size is 32 bytes (Rijndael-256), the IV is sent in the `iv`
//! multipart field and the payload in the `score` field (base64).

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use simple_rijndael::impls::RijndaelCbc;
use simple_rijndael::paddings::Pkcs7Padding;

const KEY_PREFIX: &str = "osu!-scoreburgr---------";
const BLOCK_SIZE: usize = 32;

fn score_key(osuver: &str) -> Option<Vec<u8>> {
    let mut key = format!("{KEY_PREFIX}{osuver}").into_bytes();
    match key.len() {
        16 | 24 | 32 => Some(key),
        n if n > 32 => {
            key.truncate(32);
            Some(key)
        }
        _ => None,
    }
}

/// Decrypt the score payload.
///
/// Returns the colon separated payload fields and the decrypted client hash.
pub fn decrypt_score_data(
    score_b64: &str,
    client_hash_b64: &str,
    iv_b64: &str,
    osuver: &str,
) -> Option<(Vec<String>, String)> {
    let key = score_key(osuver.trim())?;

    let iv = STANDARD.decode(iv_b64.trim()).ok()?;
    if iv.len() < BLOCK_SIZE {
        return None;
    }

    let cipher = RijndaelCbc::<Pkcs7Padding>::new(&key, BLOCK_SIZE).ok()?;

    let encrypted = STANDARD.decode(score_b64.trim()).ok()?;
    if encrypted.is_empty() || encrypted.len() % BLOCK_SIZE != 0 {
        return None;
    }

    let plain = cipher.decrypt(&iv, encrypted).ok()?;
    let text = String::from_utf8(plain).ok()?;

    let client_hash = if client_hash_b64.trim().is_empty() {
        String::new()
    } else {
        let encrypted = STANDARD.decode(client_hash_b64.trim()).ok()?;
        if encrypted.is_empty() || encrypted.len() % BLOCK_SIZE != 0 {
            String::new()
        } else {
            cipher
                .decrypt(&iv, encrypted)
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .unwrap_or_default()
        }
    };

    Some((text.split(':').map(str::to_string).collect(), client_hash))
}

/// Re-encrypt a score payload after changing its identity field. The client
/// hash (`s`) is separate and remains untouched by the gateway.
pub fn encrypt_score_data(fields: &[String], iv_b64: &str, osuver: &str) -> Option<String> {
    let key = score_key(osuver.trim())?;
    let iv = STANDARD.decode(iv_b64.trim()).ok()?;
    if iv.len() < BLOCK_SIZE {
        return None;
    }
    let cipher = RijndaelCbc::<Pkcs7Padding>::new(&key, BLOCK_SIZE).ok()?;
    let encrypted = cipher.encrypt(&iv, fields.join(":").into_bytes()).ok()?;
    Some(STANDARD.encode(encrypted))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_lengths_are_valid() {
        assert_eq!(score_key("20210520").unwrap().len(), 32);
        assert_eq!(score_key("20240101").unwrap().len(), 32);
        assert_eq!(score_key("").unwrap().len(), 24);
    }
}
