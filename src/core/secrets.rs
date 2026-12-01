use std::io;

/// Encrypt bytes for the current Windows user using DPAPI.
pub fn encrypt_secret(secret: impl AsRef<[u8]>) -> io::Result<Vec<u8>> {
    protect(secret.as_ref(), true)
}

/// Decrypt a DPAPI blob under the same Windows user account.
pub fn decrypt_secret(ciphertext: impl AsRef<[u8]>) -> io::Result<Vec<u8>> {
    protect(ciphertext.as_ref(), false)
}

#[cfg(windows)]
fn protect(bytes: &[u8], encrypt: bool) -> io::Result<Vec<u8>> {
    use std::slice;
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    };
    use windows::core::PCWSTR;

    // Both DPAPI functions allocate their output with LocalAlloc.
    struct Output(CRYPT_INTEGER_BLOB);
    impl Drop for Output {
        fn drop(&mut self) {
            if !self.0.pbData.is_null() {
                // SAFETY: pbData is the allocation returned by DPAPI.
                unsafe { LocalFree(HLOCAL(self.0.pbData.cast())) };
            }
        }
    }

    let cb_data = u32::try_from(bytes.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "DPAPI input is too large"))?;
    let input = CRYPT_INTEGER_BLOB {
        cbData: cb_data,
        // The DPAPI input blob is read-only despite the SDK's mutable pointer field.
        pbData: bytes.as_ptr().cast_mut(),
    };
    let mut output = Output(CRYPT_INTEGER_BLOB::default());
    // SAFETY: input and output remain valid for the call and optional arguments are null.
    unsafe {
        if encrypt {
            CryptProtectData(
                &input,
                PCWSTR::null(),
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output.0,
            )
        } else {
            CryptUnprotectData(
                &input,
                None,
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output.0,
            )
        }
    }
    .map_err(io::Error::other)?;

    if output.0.cbData == 0 {
        return Ok(Vec::new());
    }
    if output.0.pbData.is_null() || u64::from(output.0.cbData) > isize::MAX as u64 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid DPAPI output"));
    }
    // SAFETY: successful DPAPI calls report the initialized size of the owned allocation.
    let result = unsafe { slice::from_raw_parts(output.0.pbData, output.0.cbData as usize) };
    Ok(result.to_vec())
}

#[cfg(not(windows))]
fn protect(_bytes: &[u8], _encrypt: bool) -> io::Result<Vec<u8>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "DPAPI is available only on Windows",
    ))
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn dpapi_round_trips_bytes_and_empty_input() {
        for plain in [b"test-only-secret\0\xff".as_slice(), b"".as_slice()] {
            let encrypted = encrypt_secret(plain).unwrap();
            assert_ne!(encrypted, plain);
            assert_eq!(decrypt_secret(&encrypted).unwrap(), plain);
        }
    }

    #[test]
    fn dpapi_rejects_invalid_blobs() {
        assert!(decrypt_secret(b"invalid ciphertext").is_err());
    }
}
