use serde::{Deserialize, Deserializer, Serialize, Serializer};
#[cfg(windows)]
use std::path::Path;

#[cfg(windows)]
pub fn read_protected_file(path: &Path) -> anyhow::Result<String> {
    let stored = std::fs::read_to_string(path)?;
    anyhow::ensure!(stored.starts_with("dpapi:"), "invalid protected file");
    reveal_secret(&stored).map_err(anyhow::Error::msg)
}

#[cfg(windows)]
pub fn write_protected_file(path: &Path, value: &str) -> anyhow::Result<()> {
    let stored = protect_secret(value).map_err(anyhow::Error::msg)?;
    crate::session::write_atomic(path, &stored)
}

pub(crate) fn serialize<S: Serializer>(value: &str, serializer: S) -> Result<S::Ok, S::Error> {
    let protected = protect_secret(value).map_err(serde::ser::Error::custom)?;
    serializer.serialize_str(&protected)
}

pub(crate) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let stored = String::deserialize(deserializer)?;
    reveal_secret(&stored).map_err(serde::de::Error::custom)
}

pub(crate) mod optional {
    use super::*;

    pub(crate) fn serialize<S: Serializer>(
        value: &Option<String>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        value
            .as_deref()
            .map(protect_secret)
            .transpose()
            .map_err(serde::ser::Error::custom)?
            .serialize(serializer)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<String>, D::Error> {
        Option::<String>::deserialize(deserializer)?
            .as_deref()
            .map(reveal_secret)
            .transpose()
            .map_err(serde::de::Error::custom)
    }
}

fn protect_secret(value: &str) -> Result<String, String> {
    if value.is_empty() {
        return Ok(String::new());
    }
    #[cfg(windows)]
    {
        protect_windows(value.as_bytes(), None, None)
            .map(|bytes| format!("dpapi:{}", encode_hex(&bytes)))
    }
    #[cfg(not(windows))]
    {
        Ok(format!("plain:{value}"))
    }
}

fn reveal_secret(stored: &str) -> Result<String, String> {
    if let Some(hex) = stored.strip_prefix("dpapi:") {
        let protected = decode_hex(hex)?;
        return unprotect_secret(&protected);
    }
    Ok(stored.strip_prefix("plain:").unwrap_or(stored).to_string())
}

fn unprotect_secret(value: &[u8]) -> Result<String, String> {
    #[cfg(windows)]
    {
        let (bytes, _) = unprotect_windows(value, None)?;
        String::from_utf8(bytes).map_err(|error| error.to_string())
    }
    #[cfg(not(windows))]
    {
        String::from_utf8(value.to_vec()).map_err(|error| error.to_string())
    }
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut result = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        result.push(HEX[(byte >> 4) as usize] as char);
        result.push(HEX[(byte & 0x0f) as usize] as char);
    }
    result
}

fn decode_hex(value: &str) -> Result<Vec<u8>, String> {
    if value.len() % 2 != 0 {
        return Err("invalid encrypted value".into());
    }
    value
        .as_bytes()
        .chunks_exact(2)
        .map(|pair| {
            let high = (pair[0] as char)
                .to_digit(16)
                .ok_or_else(|| "invalid encrypted value".to_string())?;
            let low = (pair[1] as char)
                .to_digit(16)
                .ok_or_else(|| "invalid encrypted value".to_string())?;
            Ok(((high << 4) | low) as u8)
        })
        .collect()
}

#[cfg(windows)]
const STABLE_PASSWORD_ENTROPY: &[u8] = b"cu24180ncjeiu0ci1nwui";

pub(crate) fn same_stable_password(left: &str, right: &str) -> bool {
    if left == right {
        return true;
    }
    #[cfg(windows)]
    {
        use base64::{engine::general_purpose::STANDARD, Engine as _};

        let decode = |value: &str| {
            let bytes = STANDARD.decode(value).ok()?;
            unprotect_windows(&bytes, Some(STABLE_PASSWORD_ENTROPY)).ok()
        };
        decode(left)
            .zip(decode(right))
            .is_some_and(|(left, right)| left == right)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Stable's password field stores a base64 DPAPI blob. The description marks
/// the contents as an existing login hash so the client sends it as-is.
#[cfg(windows)]
pub(crate) fn stable_password(hash: &str, previous: Option<&str>) -> anyhow::Result<String> {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    const HASH_DESCRIPTION: &[u16] = &[
        b'F' as u16,
        b'a' as u16,
        b'l' as u16,
        b's' as u16,
        b'e' as u16,
        0,
    ];

    if let Some((existing, original)) = previous.and_then(|original| {
        let data = STANDARD.decode(original).ok()?;
        unprotect_windows(&data, Some(STABLE_PASSWORD_ENTROPY))
            .ok()
            .map(|decoded| (decoded, original))
    }) {
        if existing.1 && existing.0 == hash.as_bytes() {
            return Ok(original.to_owned());
        }
    }
    let encoded = protect_windows(
        hash.as_bytes(),
        Some(STABLE_PASSWORD_ENTROPY),
        Some(HASH_DESCRIPTION),
    )
    .map_err(anyhow::Error::msg)?;
    Ok(STANDARD.encode(encoded))
}

#[cfg(not(windows))]
pub(crate) fn stable_password(hash: &str, _previous: Option<&str>) -> anyhow::Result<String> {
    Ok(hash.to_owned())
}

#[cfg(windows)]
#[repr(C)]
struct DataBlob {
    size: u32,
    data: *mut u8,
}

#[cfg(windows)]
fn protect_windows(
    value: &[u8],
    entropy: Option<&[u8]>,
    description: Option<&[u16]>,
) -> Result<Vec<u8>, String> {
    use std::ffi::c_void;
    #[link(name = "crypt32")]
    extern "system" {
        fn CryptProtectData(
            input: *const DataBlob,
            description: *const u16,
            entropy: *const DataBlob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            output: *mut DataBlob,
        ) -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn LocalFree(memory: *mut c_void) -> *mut c_void;
    }

    let size = u32::try_from(value.len()).map_err(|_| "secret is too long")?;
    let input = DataBlob {
        size,
        data: value.as_ptr() as *mut u8,
    };
    let entropy = entropy.map(|bytes| DataBlob {
        size: bytes.len() as u32,
        data: bytes.as_ptr() as *mut u8,
    });
    let mut output = DataBlob {
        size: 0,
        data: std::ptr::null_mut(),
    };
    let ok = unsafe {
        CryptProtectData(
            &input,
            description.map_or(std::ptr::null(), |text| text.as_ptr()),
            entropy
                .as_ref()
                .map_or(std::ptr::null(), std::ptr::from_ref),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            1,
            &mut output,
        )
    };
    if ok == 0 {
        return Err(format!(
            "Windows DPAPI encryption failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    let bytes = unsafe { std::slice::from_raw_parts(output.data, output.size as usize).to_vec() };
    unsafe {
        LocalFree(output.data.cast());
    }
    Ok(bytes)
}

#[cfg(windows)]
fn unprotect_windows(value: &[u8], entropy: Option<&[u8]>) -> Result<(Vec<u8>, bool), String> {
    use std::ffi::c_void;
    #[link(name = "crypt32")]
    extern "system" {
        fn CryptUnprotectData(
            input: *const DataBlob,
            description: *mut *mut u16,
            entropy: *const DataBlob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            output: *mut DataBlob,
        ) -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn LocalFree(memory: *mut c_void) -> *mut c_void;
    }

    let size = u32::try_from(value.len()).map_err(|_| "secret is too long")?;
    let input = DataBlob {
        size,
        data: value.as_ptr() as *mut u8,
    };
    let mut output = DataBlob {
        size: 0,
        data: std::ptr::null_mut(),
    };
    let read_description = entropy.is_some();
    let entropy = entropy.map(|bytes| DataBlob {
        size: bytes.len() as u32,
        data: bytes.as_ptr() as *mut u8,
    });
    let mut description: *mut u16 = std::ptr::null_mut();
    let ok = unsafe {
        CryptUnprotectData(
            &input,
            if read_description {
                &mut description
            } else {
                std::ptr::null_mut()
            },
            entropy
                .as_ref()
                .map_or(std::ptr::null(), std::ptr::from_ref),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            1,
            &mut output,
        )
    };
    if ok == 0 {
        return Err(format!(
            "Windows DPAPI decryption failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    let bytes = unsafe { std::slice::from_raw_parts(output.data, output.size as usize).to_vec() };
    unsafe {
        LocalFree(output.data.cast());
    }
    let mut already_hashed = false;
    if !description.is_null() {
        // Compare the NUL-terminated DPAPI description without reading past it.
        already_hashed = "False\0"
            .encode_utf16()
            .enumerate()
            .all(|(index, ch)| unsafe { *description.add(index) == ch });
        unsafe {
            LocalFree(description.cast());
        }
    }
    Ok((bytes, already_hashed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    #[ignore = "requires an interactive Windows account with a DPAPI profile"]
    fn stable_password_round_trip() {
        use base64::{engine::general_purpose::STANDARD, Engine as _};

        let hash = format!("{:x}", md5::compute("synthetic-local-login"));
        let encoded = stable_password(&hash, Some(&hash)).unwrap();
        assert_ne!(encoded, hash);
        let bytes = STANDARD.decode(&encoded).unwrap();
        let (payload, already_hashed) =
            unprotect_windows(&bytes, Some(STABLE_PASSWORD_ENTROPY)).unwrap();
        assert!(already_hashed);
        assert_eq!(payload, hash.as_bytes());
        assert_eq!(stable_password(&hash, Some(&encoded)).unwrap(), encoded);
    }

    #[test]
    fn reads_legacy_plain_values() {
        assert_eq!(reveal_secret("sample-token").unwrap(), "sample-token");
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires an interactive Windows account with a DPAPI profile"
    )]
    fn round_trips_protected_values() {
        let value = "sample-token";
        let protected = protect_secret(value).unwrap();
        #[cfg(windows)]
        {
            assert!(protected.starts_with("dpapi:"));
            assert!(!protected.contains(value));
        }
        assert_eq!(reveal_secret(&protected).unwrap(), value);
    }
}
