use std::collections::BTreeMap;
use std::path::Path;

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateManifest {
    pub version: String,
    pub notes: String,
    pub files: BTreeMap<String, UpdateFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateFile {
    pub sha256: String,
    pub urls: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct SignedDocument {
    payload: String,
    signature: String,
}

#[derive(Debug)]
pub enum UpdateError {
    InvalidEnvelope,
    InvalidKey,
    BadSignature,
    InvalidPayload,
    NoPublicKey,
    Json(serde_json::Error),
    Io(std::io::Error),
    HashMismatch,
}

impl std::fmt::Display for UpdateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UpdateError::InvalidEnvelope => write!(f, "invalid signed document envelope"),
            UpdateError::InvalidKey => write!(f, "invalid ed25519 key"),
            UpdateError::BadSignature => write!(f, "manifest signature rejected"),
            UpdateError::InvalidPayload => write!(f, "invalid manifest payload"),
            UpdateError::NoPublicKey => write!(f, "no built-in update public key (dev build)"),
            UpdateError::Json(e) => write!(f, "json: {e}"),
            UpdateError::Io(e) => write!(f, "io: {e}"),
            UpdateError::HashMismatch => write!(f, "sha256 mismatch"),
        }
    }
}
impl std::error::Error for UpdateError {}
impl From<serde_json::Error> for UpdateError {
    fn from(e: serde_json::Error) -> Self {
        UpdateError::Json(e)
    }
}
impl From<std::io::Error> for UpdateError {
    fn from(e: std::io::Error) -> Self {
        UpdateError::Io(e)
    }
}

pub fn sign_manifest(manifest: &UpdateManifest, key: &SigningKey) -> Result<Vec<u8>, UpdateError> {
    let payload = serde_json::to_vec(manifest)?;
    let sig = key.sign(&payload);
    let doc = SignedDocument {
        payload: B64.encode(payload),
        signature: B64.encode(sig.to_bytes()),
    };
    Ok(serde_json::to_vec_pretty(&doc)?)
}

pub fn parse_public_key(public_key_b64: &str) -> Result<VerifyingKey, UpdateError> {
    let raw = B64
        .decode(public_key_b64.trim())
        .map_err(|_| UpdateError::InvalidKey)?;
    let bytes: [u8; 32] = raw.try_into().map_err(|_| UpdateError::InvalidKey)?;
    VerifyingKey::from_bytes(&bytes).map_err(|_| UpdateError::InvalidKey)
}

pub fn verify_manifest(raw: &[u8], public_key_b64: &str) -> Result<UpdateManifest, UpdateError> {
    let key = parse_public_key(public_key_b64)?;
    let doc: SignedDocument =
        serde_json::from_slice(raw).map_err(|_| UpdateError::InvalidEnvelope)?;
    let payload = B64
        .decode(doc.payload.as_bytes())
        .map_err(|_| UpdateError::InvalidEnvelope)?;
    let sig_bytes = B64
        .decode(doc.signature.as_bytes())
        .map_err(|_| UpdateError::InvalidEnvelope)?;
    let sig_arr: [u8; 64] = sig_bytes
        .try_into()
        .map_err(|_| UpdateError::InvalidEnvelope)?;
    let sig = Signature::from_bytes(&sig_arr);
    // 严格验签：拒绝弱公钥/小阶分量等非规范签名（ed25519-dalek 3.0 提供 verify_strict）。
    key.verify_strict(&payload, &sig)
        .map_err(|_| UpdateError::BadSignature)?;
    serde_json::from_slice(&payload).map_err(|_| UpdateError::InvalidPayload)
}

/// 归一化构建期公钥：`None`、空串或仅空白一律视为未配置（开发构建）。
pub fn normalize_public_key(raw: Option<&'static str>) -> Option<&'static str> {
    raw.map(str::trim).filter(|s| !s.is_empty())
}

pub fn built_in_public_key() -> Option<&'static str> {
    normalize_public_key(option_env!("MYDOUYIN_UPDATE_PUBKEY"))
}

fn verify_with_builtin_key(
    raw: &[u8],
    key: Option<&'static str>,
) -> Result<UpdateManifest, UpdateError> {
    match normalize_public_key(key) {
        Some(pubkey) => verify_manifest(raw, pubkey),
        None => Err(UpdateError::NoPublicKey),
    }
}

pub fn verify_for_build(raw: &[u8]) -> Result<UpdateManifest, UpdateError> {
    verify_with_builtin_key(raw, option_env!("MYDOUYIN_UPDATE_PUBKEY"))
}

pub fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn verify_file_sha256(path: &Path, expected_hex: &str) -> Result<(), UpdateError> {
    let data = std::fs::read(path)?;
    if sha256_hex(&data).eq_ignore_ascii_case(expected_hex.trim()) {
        Ok(())
    } else {
        Err(UpdateError::HashMismatch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_manifest() -> UpdateManifest {
        let mut files = BTreeMap::new();
        files.insert(
            "mydouyin-rs-0.1.0-windows-x64.zip".to_string(),
            UpdateFile {
                sha256: "a".repeat(64),
                urls: vec!["https://github.com/thinkdsh/mydouyin-rs/releases/download/v0.1.0/mydouyin-rs-0.1.0-windows-x64.zip".into()],
            },
        );
        UpdateManifest {
            version: "0.1.0".into(),
            notes: "- 首个版本\n- 无广告推荐流".into(),
            files,
        }
    }

    fn keypair() -> (SigningKey, VerifyingKey) {
        let sk = SigningKey::from_bytes(&[7u8; 32]);
        let vk = sk.verifying_key();
        (sk, vk)
    }

    #[test]
    fn sign_and_verify_roundtrip() {
        let (sk, vk) = keypair();
        let raw = sign_manifest(&sample_manifest(), &sk).unwrap();
        let pk = B64.encode(vk.to_bytes());
        let parsed = verify_manifest(&raw, &pk).unwrap();
        assert_eq!(parsed, sample_manifest());
    }

    #[test]
    fn rejects_tampered_payload() {
        let (sk, vk) = keypair();
        let raw = sign_manifest(&sample_manifest(), &sk).unwrap();
        let mut doc: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        let payload = doc["payload"].as_str().unwrap().to_string();
        let mut bytes = B64.decode(&payload).unwrap();
        bytes[0] ^= 0x01;
        doc["payload"] = serde_json::Value::String(B64.encode(bytes));
        let tampered = serde_json::to_vec(&doc).unwrap();
        let pk = B64.encode(vk.to_bytes());
        assert!(matches!(
            verify_manifest(&tampered, &pk),
            Err(UpdateError::BadSignature)
        ));
    }

    #[test]
    fn rejects_tampered_signature_and_wrong_key() {
        let (sk, vk) = keypair();
        let raw = sign_manifest(&sample_manifest(), &sk).unwrap();
        let mut doc: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        let mut sig = B64.decode(doc["signature"].as_str().unwrap()).unwrap();
        sig[0] ^= 0xFF;
        doc["signature"] = serde_json::Value::String(B64.encode(sig));
        let tampered = serde_json::to_vec(&doc).unwrap();
        let pk = B64.encode(vk.to_bytes());
        assert!(matches!(
            verify_manifest(&tampered, &pk),
            Err(UpdateError::BadSignature)
        ));

        let wrong = B64.encode(
            SigningKey::from_bytes(&[9u8; 32])
                .verifying_key()
                .to_bytes(),
        );
        assert!(matches!(
            verify_manifest(&raw, &wrong),
            Err(UpdateError::BadSignature)
        ));
    }

    #[test]
    fn rejects_malformed_inputs() {
        let (_, vk) = keypair();
        let pk = B64.encode(vk.to_bytes());
        assert!(matches!(
            verify_manifest(b"not json", &pk),
            Err(UpdateError::InvalidEnvelope)
        ));
        assert!(matches!(
            verify_manifest(b"{}", &pk),
            Err(UpdateError::InvalidEnvelope)
        ));
        assert!(matches!(
            verify_manifest(b"{}", "bad-key"),
            Err(UpdateError::InvalidKey)
        ));
    }

    #[test]
    fn dev_build_without_pubkey_does_not_update() {
        assert!(
            built_in_public_key().is_none(),
            "dev test build has no embedded pubkey"
        );
        assert!(matches!(
            verify_for_build(b"{}"),
            Err(UpdateError::NoPublicKey)
        ));
    }

    #[test]
    fn normalize_public_key_treats_blank_as_unset() {
        assert_eq!(normalize_public_key(None), None);
        assert_eq!(normalize_public_key(Some("")), None);
        assert_eq!(normalize_public_key(Some("   \t\n")), None);
        assert_eq!(normalize_public_key(Some("abc")), Some("abc"));
        assert_eq!(normalize_public_key(Some("  abc  ")), Some("abc"));
    }

    #[test]
    fn empty_builtin_key_returns_no_public_key() {
        let (sk, vk) = keypair();
        let raw = sign_manifest(&sample_manifest(), &sk).unwrap();
        let pk = B64.encode(vk.to_bytes());
        // 空串/纯空白/未配置（不依赖真实构建环境变量）→ NoPublicKey。
        assert!(matches!(
            verify_with_builtin_key(&raw, None),
            Err(UpdateError::NoPublicKey)
        ));
        assert!(matches!(
            verify_with_builtin_key(&raw, Some("")),
            Err(UpdateError::NoPublicKey)
        ));
        assert!(matches!(
            verify_with_builtin_key(&raw, Some("  \t\n ")),
            Err(UpdateError::NoPublicKey)
        ));
        // 合法公钥（前后空白被 trim）仍可正常验签。
        let padded: &'static str = Box::leak(format!("  {pk}  ").into_boxed_str());
        let parsed = verify_with_builtin_key(&raw, Some(padded)).unwrap();
        assert_eq!(parsed, sample_manifest());
    }

    #[test]
    fn sha256_matches_known_vector_and_file_check() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let dir = std::env::temp_dir().join(format!("mydouyin-update-hash-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("pkg.bin");
        std::fs::write(&p, b"abc").unwrap();
        assert!(verify_file_sha256(&p, &sha256_hex(b"abc")).is_ok());
        assert!(matches!(
            verify_file_sha256(&p, &sha256_hex(b"other")),
            Err(UpdateError::HashMismatch)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
