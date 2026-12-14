//! DPAPI for the current user, with no entropy and no UI: what the C# app uses for `keys.bin`, so
//! either app can read the other's file.

use std::io;
use std::ptr;

use windows_sys::Win32::Foundation::{HLOCAL, LocalFree};
use windows_sys::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};

/// Encrypts `plain` so that only this Windows user can decrypt it.
pub fn protect(plain: &[u8]) -> io::Result<Vec<u8>> { crypt(plain, true) }

/// Decrypts what [`protect`] (or the C# `ProtectedData.Protect`) produced for this user.
pub fn unprotect(sealed: &[u8]) -> io::Result<Vec<u8>> { crypt(sealed, false) }

fn crypt(data: &[u8], seal: bool) -> io::Result<Vec<u8>> {
    let len = u32::try_from(data.len()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // DPAPI does not write through the input blob.
    let input = CRYPT_INTEGER_BLOB { cbData: len, pbData: data.as_ptr().cast_mut() };
    let mut output = CRYPT_INTEGER_BLOB { cbData: 0, pbData: ptr::null_mut() };
    // SAFETY: the blobs are valid for the call; DPAPI allocates the output with LocalAlloc.
    let ok = unsafe {
        if seal {
            CryptProtectData(&input, ptr::null(), ptr::null(), ptr::null(), ptr::null(), CRYPTPROTECT_UI_FORBIDDEN, &mut output)
        } else {
            CryptUnprotectData(&input, ptr::null_mut(), ptr::null(), ptr::null(), ptr::null(), CRYPTPROTECT_UI_FORBIDDEN, &mut output)
        }
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: on success the output holds cbData bytes, freed below once copied and wiped.
    unsafe {
        let out = std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
        let copy = out.to_vec();
        if !seal {
            out.fill(0);
        }
        LocalFree(output.pbData as HLOCAL);
        Ok(copy)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let plain: Vec<u8> = (0..80).collect();
        let sealed = protect(&plain).unwrap();
        assert_ne!(sealed, plain);
        assert!(sealed.len() > plain.len());
        assert_eq!(unprotect(&sealed).unwrap(), plain);
        assert_eq!(unprotect(&protect(&[]).unwrap()).unwrap(), Vec::<u8>::new());
    }

    /// Decrypts the C# app's `%LOCALAPPDATA%\WPods\keys.bin` and checks it holds whole 40-byte
    /// records, printing only their count. Run with `cargo test -p wair-win -- --ignored live`.
    #[test]
    #[ignore = "needs keys.bin written by the C# app"]
    fn live_reads_the_csharp_keys_file() {
        let path = std::path::Path::new(&std::env::var_os("LOCALAPPDATA").unwrap()).join(r"WPods\keys.bin");
        let mut plain = unprotect(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(plain.len() % 40, 0);
        println!("{} key records", plain.len() / 40);
        plain.fill(0);
    }

    #[test]
    fn refuses_tampered_data() {
        let mut sealed = protect(b"keys").unwrap();
        let last = sealed.len() - 1;
        sealed[last] ^= 0xFF;
        assert!(unprotect(&sealed).is_err());
        assert!(unprotect(b"not dpapi").is_err());
    }
}
