//! 更新清单签名工具（开发/CI 用）。
//!
//! 用法：
//!   sign_manifest keygen <out-private.txt>                     生成 32 字节种子私钥并写入文件，打印公钥
//!   sign_manifest sign <private-key-file> <manifest.json> <out-signed.json>
//!   sign_manifest verify <public-key-b64> <signed.json>
//!
//! 安全约定：
//! - `keygen` 仅用于开发与联调，种子由系统时间纳米、进程 ID 与计数器混合后 SHA-256 派生，
//!   不具备密码学随机性；生产发布私钥必须由 CI 安全环境生成并离线保存。
//! - `verify` 失败时打印 `verify failed: <reason>` 并以退出码 1 结束。

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use ed25519_dalek::SigningKey;
use mydouyin_core::update::{sign_manifest, verify_manifest, UpdateManifest};
use sha2::{Digest, Sha256};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("keygen") => {
            if args.len() != 2 {
                usage();
            }
            if let Err(err) = keygen(Path::new(&args[1])) {
                eprintln!("keygen failed: {err}");
                std::process::exit(1);
            }
        }
        Some("sign") => {
            if args.len() != 4 {
                usage();
            }
            if let Err(err) = sign(
                Path::new(&args[1]),
                Path::new(&args[2]),
                Path::new(&args[3]),
            ) {
                eprintln!("sign failed: {err}");
                std::process::exit(1);
            }
        }
        Some("verify") => {
            if args.len() != 3 {
                usage();
            }
            if let Err(err) = verify(&args[1], Path::new(&args[2])) {
                eprintln!("verify failed: {err}");
                std::process::exit(1);
            }
        }
        _ => usage(),
    }
}

fn usage() -> ! {
    eprintln!(
        "usage: keygen <out> | sign <key> <manifest.json> <out.json> | verify <pub-b64> <signed.json>"
    );
    std::process::exit(2);
}

/// 仅用于开发工具的弱种子：时间纳米 + 进程 ID + 计数器经 SHA-256 混合成 32 字节。
/// 生产私钥必须由 CI 的 CSPRNG 生成并离线保管，绝不使用本函数。
fn dev_seed() -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"mydouyin-dev-update-key-v1");
    hasher.update(std::process::id().to_le_bytes());
    for counter in 0u8..4 {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        hasher.update(nanos.to_le_bytes());
        hasher.update([counter]);
    }
    let digest = hasher.finalize();
    let mut seed = [0u8; 32];
    seed.copy_from_slice(&digest);
    seed
}

fn keygen(out_private: &Path) -> Result<(), String> {
    let seed = dev_seed();
    let sk = SigningKey::from_bytes(&seed);
    let public_b64 = B64.encode(sk.verifying_key().to_bytes());
    let private_b64 = B64.encode(sk.to_bytes());
    std::fs::write(out_private, format!("{private_b64}\n"))
        .map_err(|e| format!("write {}: {e}", out_private.display()))?;
    println!("private_key_b64={private_b64}");
    println!("public_key_b64={public_b64}");
    eprintln!(
        "note: dev-only key written to {}; production release keys must be generated in CI",
        out_private.display()
    );
    Ok(())
}

fn read_private_key(path: &Path) -> Result<SigningKey, String> {
    let raw = std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let bytes = B64
        .decode(raw.trim())
        .map_err(|_| format!("{} is not valid base64", path.display()))?;
    let seed: [u8; 32] = bytes
        .try_into()
        .map_err(|_| format!("{} must decode to 32 bytes", path.display()))?;
    Ok(SigningKey::from_bytes(&seed))
}

fn sign(key_path: &Path, manifest_path: &Path, out_path: &Path) -> Result<(), String> {
    let sk = read_private_key(key_path)?;
    let manifest_raw = std::fs::read(manifest_path)
        .map_err(|e| format!("read {}: {e}", manifest_path.display()))?;
    let manifest: UpdateManifest = serde_json::from_slice(&manifest_raw)
        .map_err(|e| format!("parse {}: {e}", manifest_path.display()))?;
    let signed = sign_manifest(&manifest, &sk).map_err(|e| format!("sign: {e}"))?;
    std::fs::write(out_path, &signed).map_err(|e| format!("write {}: {e}", out_path.display()))?;
    Ok(())
}

fn verify(public_key_b64: &str, signed_path: &Path) -> Result<(), String> {
    let raw =
        std::fs::read(signed_path).map_err(|e| format!("read {}: {e}", signed_path.display()))?;
    let manifest = verify_manifest(&raw, public_key_b64).map_err(|e| e.to_string())?;
    println!(
        "OK version={} files={}",
        manifest.version,
        manifest.files.len()
    );
    Ok(())
}
