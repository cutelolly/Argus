//! 持久化任务存储的完整性保护。
//!
//! 任务文件记录了用户各程序的使用时长，因此静默篡改它就等于重写用户自己的
//! 历史。采用两层防护：
//!
//! 1. 一条 SHA-256 哈希链，外加每次保存时新生成的随机 nonce。这能检测意外损坏
//!    （被截断的半写入、磁盘磨损），并阻止把一份旧的整文件副本当作新文件
//!    重放。
//! 2. 对哈希的 ed25519 签名。验签公钥内嵌在文件里，而签名私钥绝不明文落盘：
//!    它用 Windows DPAPI 封存在当前用户账户上。换一个用户，或把文件夹复制到
//!    另一台机器，都无法复刻该签名，因此那里的篡改能被检测到。同一用户的
//!    管理员仍能解开这个密钥；对一份本地使用记录而言，这是可接受的边界。
//!
//! 旧的 v1 存储没有完整性块。读取时予以接受，并在下次保存时升级为带签名的
//! v2 块，因此已有用户数据绝不会被拒绝。

use std::io::{self, Write};
use std::path::Path;

use ed25519_dalek::{Signer, SigningKey, Verifier, VerifyingKey};
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// 追加到任务存储末尾的磁盘完整性块。所有字段都带 `#[serde(default)]`，
/// 以便 v1 文件（没有该块）仍能反序列化。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct IntegrityBlock {
    /// 本块所签名的规范化存储字节的 SHA-256 十六进制摘要。
    pub hash: String,
    /// 上一次保存的 [`IntegrityBlock::hash`]；第一次带签名保存时的链头为全零。
    pub prev_hash: String,
    /// 每次保存随机生成的 nonce，使旧副本无法整文件重放。
    pub nonce: String,
    /// 写入该块时的 Unix 毫秒墙钟时间。
    pub saved_at: i64,
    /// 对 `hash || prev_hash || nonce` 拼接结果的 ed25519 签名（十六进制）。
    pub signature: String,
    /// 产生 [`IntegrityBlock::signature`] 的公钥（十六进制）。放在文件里，使验签
    /// 无需内嵌常量；仅篡改公钥无法通过，因为签名仍须与哈希匹配。
    pub public_key: String,
}

/// 校验已加载存储的结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IntegrityStatus {
    /// 没有完整性块：这是旧版 v1 存储。下次保存时升级。
    Legacy,
    /// 有完整性块，且签名按其内嵌公钥验证通过。
    Valid,
    /// 有完整性块，但哈希或签名不匹配。调用方应回退到备份副本，或保留损坏文件。
    Tampered,
}

/// 计算待签名存储字节的规范化 SHA-256 十六进制摘要。我们直接哈希**已经序列化
/// 好**的字节，而不是重新序列化，这样真正写到磁盘上的内容就是被验证的内容。
pub fn hash_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex(hasher.finalize().as_slice())
}

/// 增量 SHA-256 计算器。用于在读取时按段哈希磁盘字节，避免为了去掉
/// `hash`/`integrity` 字段而复制一整份正文。
pub struct StreamHasher(Sha256);

impl StreamHasher {
    pub fn new() -> Self {
        Self(Sha256::new())
    }

    pub fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    pub fn finish_hex(self) -> String {
        hex(self.0.finalize().as_slice())
    }
}

impl Default for StreamHasher {
    fn default() -> Self {
        Self::new()
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(hex: &str) -> Option<Vec<u8>> {
    if hex.len() % 2 != 0 {
        return None;
    }
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok())
        .collect()
}

/// ed25519 签名所覆盖的字节。把 prev_hash 与 nonce 绑进被签名的消息，意味着
/// 攻击者若想换掉链头或重放旧 nonce，必然使签名失效。
fn signed_message(hash: &str, prev_hash: &str, nonce: &str) -> Vec<u8> {
    let mut msg = Vec::with_capacity(hash.len() + prev_hash.len() + nonce.len());
    msg.extend_from_slice(hash.as_bytes());
    msg.extend_from_slice(prev_hash.as_bytes());
    msg.extend_from_slice(nonce.as_bytes());
    msg
}

/// 加载签名密钥，首次使用时创建并用 DPAPI 封存。封存后的 blob 以 `<name>.key`
/// 存放于任务文件同目录。DPAPI 把它绑定到当前 Windows 用户。在非 Windows
/// 目标上（测试），回退到内存密钥，使逻辑仍可测试。
pub fn signing_key(key_path: &Path) -> io::Result<SigningKey> {
    if let Some(key) = read_signing_key(key_path)? {
        return Ok(key);
    }
    create_signing_key(key_path)
}

/// 封存密钥文件的最大字节数：密钥只有 32 字节，封存后远小于该上限，
/// 拒绝异常大的文件避免恶意替换密钥文件时分配过多内存。
const MAX_SEALED_KEY_BYTES: usize = 4096;

/// 只读取已有的签名密钥，不存在时返回 `None` 而不创建。用于加载时比对
/// 公钥指纹，避免加载旧文件时产生副作用。
pub fn read_signing_key(key_path: &Path) -> io::Result<Option<SigningKey>> {
    #[cfg(windows)]
    {
        if !key_path.exists() {
            return Ok(None);
        }
        unseal_key(key_path).map(Some)
    }
    #[cfg(not(windows))]
    {
        let _ = key_path;
        // 测试 / 非 Windows：确定性的内存密钥，使签名逻辑在没有 DPAPI 时仍可测试。
        Ok(Some(SigningKey::from_bytes(&[7u8; 32])))
    }
}

/// 公钥的十六进制形式；与签名块中记录的 `public_key` 可直接比较。
pub fn public_key_hex(key: &SigningKey) -> String {
    hex(&key.verifying_key().to_bytes())
}

#[cfg(windows)]
fn unseal_key(key_path: &Path) -> io::Result<SigningKey> {
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptUnprotectData,
    };
    let sealed = std::fs::read(key_path)?;
    if sealed.is_empty() || sealed.len() > MAX_SEALED_KEY_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "sealed key file has an invalid size",
        ));
    }
    let input = CRYPT_INTEGER_BLOB {
        cbData: sealed.len() as u32,
        pbData: sealed.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY：input 指向我们自有的缓冲区；输出字节在函数返回前被复制进
    // 一个自有的 Vec，随后用 LocalFree 释放 DPAPI 分配的内存。
    unsafe {
        CryptUnprotectData(
            &input,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    }
    .map_err(|e| io::Error::other(format!("DPAPI unwrap failed: {e}")))?;
    if output.pbData.is_null() || output.cbData == 0 {
        return Err(io::Error::other("DPAPI returned an empty key"));
    }
    let mut bytes = unsafe {
        let bytes = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(output.pbData as *mut core::ffi::c_void)));
        bytes
    };
    if bytes.len() != 32 {
        bytes.fill(0);
        return Err(io::Error::other("unsealed key is not 32 bytes"));
    }
    let mut secret = [0u8; 32];
    secret.copy_from_slice(&bytes);
    bytes.fill(0);
    let key = SigningKey::from_bytes(&secret);
    secret.fill(0);
    Ok(key)
}

#[cfg(windows)]
fn create_signing_key(key_path: &Path) -> io::Result<SigningKey> {
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData,
    };
    // 首次运行：生成密钥、按当前用户封存、把 blob 落盘。
    let key = SigningKey::generate(&mut OsRng);
    let mut secret = key.to_bytes();
    let input = CRYPT_INTEGER_BLOB {
        cbData: secret.len() as u32,
        pbData: secret.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    let protected = unsafe {
        CryptProtectData(
            &input,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    secret.fill(0);
    protected.map_err(|e| io::Error::other(format!("DPAPI seal failed: {e}")))?;
    if output.pbData.is_null() || output.cbData == 0 {
        return Err(io::Error::other("DPAPI returned an empty blob"));
    }
    let sealed = unsafe {
        let sealed = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(output.pbData as *mut core::ffi::c_void)));
        sealed
    };
    if let Some(parent) = key_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // 先写临时文件并刷盘再改名，避免密钥文件留下半截内容后无法解密。
    let temporary = key_path.with_extension(format!("tmp-{}", std::process::id()));
    let result = (|| -> io::Result<()> {
        let mut file = std::fs::File::create(&temporary)?;
        file.write_all(&sealed)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, key_path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result?;
    Ok(key)
}

#[cfg(not(windows))]
fn create_signing_key(_key_path: &Path) -> io::Result<SigningKey> {
    Ok(SigningKey::from_bytes(&[7u8; 32]))
}

/// 为 `store_bytes` 构建并签名一个新的完整性块。运行时写入路径使用
/// [`seal_digest`] 避免重复哈希，这里保留完整入口供测试与兼容调用。
#[cfg_attr(not(test), allow(dead_code))]
pub fn seal(
    store_bytes: &[u8],
    prev_hash: &str,
    saved_at: i64,
    key: &SigningKey,
) -> IntegrityBlock {
    seal_digest(&hash_bytes(store_bytes), prev_hash, saved_at, key)
}

/// 用已经计算好的 SHA-256 摘要签名，避免对大文件重复哈希。
pub fn seal_digest(hash: &str, prev_hash: &str, saved_at: i64, key: &SigningKey) -> IntegrityBlock {
    let nonce = hex(&rand::random::<[u8; 16]>());
    let message = signed_message(hash, prev_hash, &nonce);
    let signature = hex(&key.sign(&message).to_bytes());
    IntegrityBlock {
        hash: hash.to_string(),
        prev_hash: prev_hash.to_string(),
        nonce,
        saved_at,
        signature,
        public_key: hex(&key.verifying_key().to_bytes()),
    }
}

/// 用块所声称要签名的存储字节校验一个已加载的块。
pub fn verify(block: &IntegrityBlock, store_bytes: &[u8]) -> IntegrityStatus {
    if block.hash.is_empty() {
        return IntegrityStatus::Legacy;
    }
    verify_digest(block, &hash_bytes(store_bytes))
}

/// 用已经计算好的摘要校验块：摘要必须等于块记录的哈希，且签名有效。
pub fn verify_digest(block: &IntegrityBlock, digest: &str) -> IntegrityStatus {
    if block.hash.is_empty() {
        return IntegrityStatus::Legacy;
    }
    if digest != block.hash {
        return IntegrityStatus::Tampered;
    }
    // 签名必须用块自带的公钥验签通过。
    let Some(pub_bytes) = unhex(&block.public_key) else {
        return IntegrityStatus::Tampered;
    };
    let Ok(pub_key) =
        VerifyingKey::from_bytes(pub_bytes.as_slice().try_into().unwrap_or(&[0u8; 32]))
    else {
        return IntegrityStatus::Tampered;
    };
    let Some(sig_bytes) = unhex(&block.signature) else {
        return IntegrityStatus::Tampered;
    };
    let Ok(sig) = sig_bytes.as_slice().try_into() else {
        return IntegrityStatus::Tampered;
    };
    let message = signed_message(&block.hash, &block.prev_hash, &block.nonce);
    match pub_key.verify(&message, &ed25519_dalek::Signature::from_bytes(&sig)) {
        Ok(()) => IntegrityStatus::Valid,
        Err(_) => IntegrityStatus::Tampered,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_key(name: &str) -> std::path::PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "argus-integrity-test-{name}-{}",
            std::process::id()
        ));
        p
    }

    #[test]
    fn seal_then_verify_roundtrips() {
        let key = signing_key(&temp_key("roundtrip")).unwrap();
        let bytes = b"{\"version\":2,\"tasks\":[]}";
        let block = seal(bytes, &hex(&[0u8; 32]), 1_700_000_000_000, &key);
        assert_eq!(verify(&block, bytes), IntegrityStatus::Valid);
    }

    #[test]
    fn tampered_bytes_are_detected() {
        let key = signing_key(&temp_key("tamper")).unwrap();
        let bytes = b"{\"version\":2,\"tasks\":[]}";
        let block = seal(bytes, "", 1_700_000_000_000, &key);
        let mut edited = bytes.to_vec();
        edited[16] = b'X';
        assert_eq!(verify(&block, &edited), IntegrityStatus::Tampered);
    }

    #[test]
    fn forged_signature_from_another_key_fails() {
        let bytes = b"{\"version\":2}";
        let signer = signing_key(&temp_key("forge-sign")).unwrap();
        let block = seal(bytes, "", 1_700_000_000_000, &signer);
        // 不同的密钥无法为这个块产生有效签名。
        let attacker = SigningKey::from_bytes(&[9u8; 32]);
        let msg = signed_message(&block.hash, &block.prev_hash, &block.nonce);
        let bad = hex(&attacker.sign(&msg).to_bytes());
        let mut forged = block.clone();
        forged.signature = bad;
        assert_eq!(verify(&forged, bytes), IntegrityStatus::Tampered);
    }

    #[test]
    fn legacy_block_is_recognized() {
        let empty = IntegrityBlock::default();
        assert_eq!(verify(&empty, b"anything"), IntegrityStatus::Legacy);
    }
}
