//! ローカルシークレット (IMAP パスワード, Jev API キー) の保存・復号。
//!
//! cron / タスクスケジューラからの無人実行でも確実に復号できる必要があるため、
//! OS のクレデンシャルストアではなく、ローカルに生成した鍵ファイルによる
//! 対称鍵暗号化を採用している。この方式の比較検討は
//! `docs/adrs/0003-secret-storage.md` を参照。
//!
//! **脅威モデル:** この暗号化は「DB の誤共有・誤閲覧によるうっかり漏洩」を
//! 防ぐためのものであり、鍵ファイル (`secret.key`) も同じディレクトリに
//! 同じパーミッションで置かれるため、同一 OS ユーザー権限を奪われた攻撃者に
//! 対する防御にはならない。実効的な防御境界は `~/.mailsentry` のファイル
//! パーミッションである。

use std::fs;
use std::path::Path;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use chacha20poly1305::aead::{Aead, AeadCore, KeyInit, OsRng};
use chacha20poly1305::{ChaCha20Poly1305, Key, KeySizeUser, Nonce};

use crate::error::{CoreError, Result};
use crate::paths;

const NONCE_LEN: usize = 12;

/// 保存されている参照 (`secret_ref` 等) から、平文のシークレットを得る。
pub trait SecretResolver {
    fn resolve(&self, secret_ref: &str) -> Result<String>;
}

/// 参照は、[`SecretBox::encrypt`] が返した暗号文そのもの。
impl SecretResolver for SecretBox {
    fn resolve(&self, secret_ref: &str) -> Result<String> {
        self.decrypt(secret_ref)
    }
}

/// 鍵ファイルを保持し、暗号化/復号を行う。
pub struct SecretBox {
    cipher: ChaCha20Poly1305,
}

impl SecretBox {
    /// 鍵ファイルが存在すれば読み込み、なければ新規生成して保存する。
    pub fn load_or_create(key_path: &Path) -> Result<Self> {
        let key_bytes = if key_path.exists() {
            load_key(key_path)?
        } else {
            create_key(key_path)?
        };

        if key_bytes.len() != ChaCha20Poly1305::key_size() {
            return Err(CoreError::InvalidKeyFile {
                path: key_path.to_path_buf(),
            });
        }
        let key = Key::from_slice(&key_bytes);
        Ok(Self {
            cipher: ChaCha20Poly1305::new(key),
        })
    }

    /// 平文を暗号化し、`base64(nonce || ciphertext)` 形式の文字列として返す。
    pub fn encrypt(&self, plaintext: &str) -> Result<String> {
        let nonce = ChaCha20Poly1305::generate_nonce(&mut OsRng);
        let ciphertext = self
            .cipher
            .encrypt(&nonce, plaintext.as_bytes())
            .map_err(|_| CoreError::Encrypt)?;

        let mut combined = Vec::with_capacity(NONCE_LEN + ciphertext.len());
        combined.extend_from_slice(&nonce);
        combined.extend_from_slice(&ciphertext);
        Ok(BASE64.encode(combined))
    }

    /// [`Self::encrypt`] が返した文字列を復号する。
    pub fn decrypt(&self, encoded: &str) -> Result<String> {
        let combined = BASE64.decode(encoded).map_err(|_| CoreError::Decrypt)?;
        if combined.len() < NONCE_LEN {
            return Err(CoreError::Decrypt);
        }
        let (nonce_bytes, ciphertext) = combined.split_at(NONCE_LEN);
        let nonce = Nonce::from_slice(nonce_bytes);
        let plaintext = self
            .cipher
            .decrypt(nonce, ciphertext)
            .map_err(|_| CoreError::Decrypt)?;
        String::from_utf8(plaintext).map_err(|_| CoreError::Decrypt)
    }
}

fn load_key(key_path: &Path) -> Result<Vec<u8>> {
    let encoded = fs::read_to_string(key_path)?;
    BASE64
        .decode(encoded.trim())
        .map_err(|_| CoreError::InvalidKeyFile {
            path: key_path.to_path_buf(),
        })
}

fn create_key(key_path: &Path) -> Result<Vec<u8>> {
    let key = ChaCha20Poly1305::generate_key(&mut OsRng);
    fs::write(key_path, BASE64.encode(key))?;
    paths::set_file_private(key_path)?;
    Ok(key.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encrypt_then_decrypt_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let key_path = tmp.path().join("secret.key");
        let secret_box = SecretBox::load_or_create(&key_path).unwrap();

        let ciphertext = secret_box.encrypt("hunter2").unwrap();
        assert_ne!(ciphertext, "hunter2");

        let plaintext = secret_box.decrypt(&ciphertext).unwrap();
        assert_eq!(plaintext, "hunter2");
    }

    #[test]
    fn key_file_is_created_and_reusable_across_instances() {
        let tmp = tempfile::tempdir().unwrap();
        let key_path = tmp.path().join("secret.key");

        let ciphertext = {
            let secret_box = SecretBox::load_or_create(&key_path).unwrap();
            secret_box.encrypt("s3cr3t").unwrap()
        };
        assert!(key_path.exists());

        // 別インスタンスとして鍵ファイルを再読込しても復号できる。
        let reloaded = SecretBox::load_or_create(&key_path).unwrap();
        assert_eq!(reloaded.decrypt(&ciphertext).unwrap(), "s3cr3t");
    }

    #[test]
    fn decrypting_garbage_fails_instead_of_panicking() {
        let tmp = tempfile::tempdir().unwrap();
        let key_path = tmp.path().join("secret.key");
        let secret_box = SecretBox::load_or_create(&key_path).unwrap();

        assert!(secret_box.decrypt("not-valid-base64!!").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn key_file_has_0600_permissions_on_unix() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let key_path = tmp.path().join("secret.key");
        SecretBox::load_or_create(&key_path).unwrap();

        let mode = fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}
