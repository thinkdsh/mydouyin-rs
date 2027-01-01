use std::ffi::c_void;

use windows::Win32::Foundation::{LocalFree, HLOCAL};
use windows::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};

#[derive(Debug)]
pub enum SecureError {
    Windows(windows::core::Error),
    Io(std::io::Error),
    BadCipher,
}

impl std::fmt::Display for SecureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SecureError::Windows(e) => write!(f, "dpapi: {e}"),
            SecureError::Io(e) => write!(f, "io: {e}"),
            SecureError::BadCipher => write!(f, "empty cipher"),
        }
    }
}
impl std::error::Error for SecureError {}
impl From<windows::core::Error> for SecureError {
    fn from(e: windows::core::Error) -> Self {
        SecureError::Windows(e)
    }
}
impl From<std::io::Error> for SecureError {
    fn from(e: std::io::Error) -> Self {
        SecureError::Io(e)
    }
}

fn blob(data: &[u8]) -> CRYPT_INTEGER_BLOB {
    CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr() as *mut u8,
    }
}

pub fn protect(plain: &[u8]) -> Result<Vec<u8>, SecureError> {
    unsafe {
        let input = blob(plain);
        let mut output = CRYPT_INTEGER_BLOB::default();
        CryptProtectData(
            &input,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )?;
        let out = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        LocalFree(Some(HLOCAL(output.pbData as *mut c_void)));
        Ok(out)
    }
}

pub fn unprotect(cipher: &[u8]) -> Result<Vec<u8>, SecureError> {
    if cipher.is_empty() {
        return Err(SecureError::BadCipher);
    }
    unsafe {
        let input = blob(cipher);
        let mut output = CRYPT_INTEGER_BLOB::default();
        CryptUnprotectData(
            &input,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )?;
        let out = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        LocalFree(Some(HLOCAL(output.pbData as *mut c_void)));
        Ok(out)
    }
}

pub fn write_private(path: &std::path::Path, plain: &[u8]) -> Result<(), SecureError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let cipher = protect(plain)?;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, &cipher)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

pub fn read_private(path: &std::path::Path) -> Result<Vec<u8>, SecureError> {
    let cipher = std::fs::read(path)?;
    unprotect(&cipher)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_no_plaintext_on_disk() {
        let dir = std::env::temp_dir().join(format!("mydouyin-secure-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("cookies.json");
        let secret = br#"{"sessionid":"SECRET_SESSIONID_VALUE","uid":"42"}"#;
        write_private(&path, secret).unwrap();
        let raw = std::fs::read(&path).unwrap();
        assert!(!raw
            .windows(b"SECRET_SESSIONID_VALUE".len())
            .any(|w| w == b"SECRET_SESSIONID_VALUE"));
        assert_eq!(read_private(&path).unwrap(), secret);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tampered_cipher_is_rejected() {
        let mut c = protect(b"hello").unwrap();
        let last = c.len() - 1;
        c[last] ^= 0xFF;
        assert!(unprotect(&c).is_err());
    }

    #[test]
    fn empty_cipher_is_rejected() {
        assert!(matches!(unprotect(&[]), Err(SecureError::BadCipher)));
    }
}
