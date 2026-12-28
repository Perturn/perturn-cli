//! Native in-process Windows DPAPI (`CurrentUser` scope) compatible with Perturn's
//! `*.dpapi` base64 files written by PowerShell's `ProtectedData::Protect`.

#[cfg(windows)]
#[allow(unsafe_code)]
pub mod win {
    use std::ptr;

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    };

    /// Encrypts UTF-8 plaintext with CurrentUser DPAPI and returns standard base64.
    pub fn protect(secret: &str) -> Result<String, String> {
        let mut input = secret.as_bytes().to_vec();
        let in_blob = CRYPT_INTEGER_BLOB {
            cbData: u32::try_from(input.len()).map_err(|_| "secret too large for DPAPI")?,
            pbData: input.as_mut_ptr(),
        };
        let mut out_blob = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: ptr::null_mut(),
        };

        // SAFETY: `in_blob` points to valid memory for the duration of the call; `out_blob`
        // receives a heap buffer allocated by Windows that we immediately copy and `LocalFree`.
        let ok = unsafe {
            CryptProtectData(
                &raw const in_blob,
                ptr::null(),
                ptr::null(),
                ptr::null_mut(),
                ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &raw mut out_blob,
            )
        };
        wipe_bytes(&mut input);
        if ok == 0 || out_blob.pbData.is_null() {
            return Err("CryptProtectData failed".to_string());
        }

        // SAFETY: `out_blob.pbData` is valid for `out_blob.cbData` bytes until `LocalFree`.
        let encoded = unsafe {
            let slice = std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize);
            let s = STANDARD.encode(slice);
            LocalFree(out_blob.pbData.cast());
            s
        };
        Ok(encoded)
    }

    /// Decrypts a standard base64 CurrentUser DPAPI blob back into UTF-8 plaintext.
    pub fn unprotect(blob_b64: &str) -> Result<String, String> {
        let mut raw = STANDARD
            .decode(blob_b64.trim())
            .map_err(|e| format!("invalid base64 DPAPI blob: {e}"))?;
        let in_blob = CRYPT_INTEGER_BLOB {
            cbData: u32::try_from(raw.len()).map_err(|_| "DPAPI blob too large")?,
            pbData: raw.as_mut_ptr(),
        };
        let mut out_blob = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: ptr::null_mut(),
        };

        // SAFETY: `in_blob` points to valid decoded bytes; `out_blob` is allocated by Windows
        // and freed immediately with `LocalFree` after copying out.
        let ok = unsafe {
            CryptUnprotectData(
                &raw const in_blob,
                ptr::null_mut(),
                ptr::null(),
                ptr::null_mut(),
                ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &raw mut out_blob,
            )
        };
        if ok == 0 || out_blob.pbData.is_null() {
            return Err("CryptUnprotectData failed".to_string());
        }

        // SAFETY: `out_blob.pbData` is valid for `out_blob.cbData` bytes until `LocalFree`.
        let mut bytes = unsafe {
            let slice = std::slice::from_raw_parts_mut(out_blob.pbData, out_blob.cbData as usize);
            let v = slice.to_vec();
            wipe_bytes(slice);
            LocalFree(out_blob.pbData.cast());
            v
        };
        let res = String::from_utf8(bytes.clone())
            .map_err(|e| format!("DPAPI plaintext was not UTF-8: {e}"));
        wipe_bytes(&mut bytes);
        res
    }

    fn wipe_bytes(buf: &mut [u8]) {
        for b in buf {
            // SAFETY: `b` is a valid mutable reference to an initialized byte in `buf`.
            unsafe { ptr::write_volatile(b, 0) };
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn dpapi_roundtrip_current_user() {
            let fixture = format!("{}_{}", "amrr", "roundtrip_fixture_123456");
            let blob = protect(&fixture).expect("dpapi protect");
            assert_ne!(blob, fixture);
            let recovered = unprotect(&blob).expect("dpapi unprotect");
            assert_eq!(recovered, fixture);
        }
    }
}
