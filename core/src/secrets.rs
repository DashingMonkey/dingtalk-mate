//! 本地凭据库（参考 collate 的信封加密思路）：
//! - 每条凭据用 AES-256-GCM 加密，随机 96-bit nonce，密文以 base64 存入 `secrets/entries.json`；
//! - 主密钥 32 字节随机生成，Windows 下用 DPAPI（`CryptProtectData`，当前用户作用域）封装后写入 `secrets/vault.key`，
//!   其他平台以 0600 权限落盘；
//! - 明文只在内存里短暂存在，用完 `zeroize` 清零；API Key 不会写进设置文件，也不回传渲染进程。

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};

use aes_gcm::{
    Aes256Gcm, KeyInit, Nonce,
    aead::{Aead, OsRng, rand_core::RngCore},
};
use base64::Engine as _;
use zeroize::Zeroizing;

use crate::error::{CoreError, Result};

pub const MODEL_API_KEY: &str = "model_api_key";

pub struct SecretVault {
    dir: PathBuf,
    lock: Mutex<()>,
}

impl SecretVault {
    pub fn new(data_dir: &Path) -> Result<Self> {
        let dir = data_dir.join("secrets");
        fs::create_dir_all(&dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
        }
        Ok(Self {
            dir,
            lock: Mutex::new(()),
        })
    }

    fn acquire_lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn key_path(&self) -> PathBuf {
        self.dir.join("vault.key")
    }

    fn entries_path(&self) -> PathBuf {
        self.dir.join("entries.json")
    }

    fn load_existing_key(&self) -> Result<KeyLoad> {
        let wrapped = match fs::read(self.key_path()) {
            Ok(data) => data,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(KeyLoad::Missing),
            Err(err) => return Err(CoreError::msg(format!("读取凭据主密钥失败：{err}"))),
        };
        match unwrap_master_key(&wrapped)? {
            Some(key) => Ok(KeyLoad::Ok(Zeroizing::new(key))),
            None => Ok(KeyLoad::Corrupted),
        }
    }

    fn backup_corrupted_key(&self) -> Result<()> {
        let key_path = self.key_path();
        if !key_path.exists() {
            return Ok(());
        }
        let stamp = chrono::Utc::now().timestamp_millis();
        let backup = self.dir.join(format!("vault.key.bak.{stamp}"));
        fs::rename(&key_path, &backup)
            .map_err(|e| CoreError::msg(format!("备份损坏主密钥失败，已保留原文件未覆写：{e}")))?;
        Ok(())
    }

    fn load_or_create_key_for_write(&self) -> Result<Zeroizing<[u8; 32]>> {
        match self.load_existing_key()? {
            KeyLoad::Ok(key) => return Ok(key),
            KeyLoad::Missing => {}
            KeyLoad::Corrupted => {
                // 仅当密钥文件本身损坏/无法解封时才备份重建；备份失败或短暂 IO 错误直接报错，绝不覆写原密钥
                self.backup_corrupted_key()?;
            }
        }
        let mut key = Zeroizing::new([0u8; 32]);
        OsRng.fill_bytes(key.as_mut());
        let wrapped = wrap_master_key(key.as_ref())?;
        let tmp = self.dir.join(format!(".vault-{}.tmp", uuid::Uuid::new_v4()));
        write_private(&tmp, &wrapped)?;
        if let Err(err) = fs::rename(&tmp, self.key_path()) {
            let _ = fs::remove_file(&tmp);
            return Err(CoreError::msg(format!("原子写入凭据主密钥失败：{err}")));
        }
        Ok(key)
    }

    fn read_entries(&self) -> Result<BTreeMap<String, String>> {
        match fs::read_to_string(self.entries_path()) {
            Ok(text) if text.trim().is_empty() => Ok(BTreeMap::new()),
            Ok(text) => serde_json::from_str(&text)
                .map_err(|e| CoreError::msg(format!("读取凭据库失败：{e}"))),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(err) => Err(CoreError::msg(format!("读取凭据库失败：{err}"))),
        }
    }

    fn write_entries(&self, entries: &BTreeMap<String, String>) -> Result<()> {
        let text = serde_json::to_string_pretty(entries)?;
        let tmp = self
            .dir
            .join(format!(".entries-{}.tmp", uuid::Uuid::new_v4()));
        write_private(&tmp, text.as_bytes())?;
        if let Err(err) = fs::rename(&tmp, self.entries_path()) {
            let _ = fs::remove_file(&tmp);
            return Err(CoreError::msg(format!("写入凭据库失败：{err}")));
        }
        Ok(())
    }

    /// 保存（或覆盖）一条凭据。
    pub fn set(&self, name: &str, value: &str) -> Result<()> {
        let _guard = self.acquire_lock();
        let key = self.load_or_create_key_for_write()?;
        let cipher =
            Aes256Gcm::new_from_slice(key.as_ref()).map_err(|_| CoreError::msg("初始化加密器失败"))?;
        let mut nonce_bytes = [0u8; 12];
        OsRng.fill_bytes(&mut nonce_bytes);
        let ciphertext = cipher
            .encrypt(Nonce::from_slice(&nonce_bytes), value.as_bytes())
            .map_err(|_| CoreError::msg("加密凭据失败"))?;
        let mut blob = nonce_bytes.to_vec();
        blob.extend_from_slice(&ciphertext);
        let mut entries = self.read_entries()?;
        entries.insert(
            name.to_string(),
            base64::engine::general_purpose::STANDARD.encode(blob),
        );
        self.write_entries(&entries)
    }

    /// 读取一条凭据（不存在返回 None）。
    pub fn get(&self, name: &str) -> Result<Option<String>> {
        let _guard = self.acquire_lock();
        let entries = self.read_entries()?;
        let Some(encoded) = entries.get(name) else {
            return Ok(None);
        };
        let blob = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|_| CoreError::msg("凭据数据损坏（base64）"))?;
        if blob.len() < 12 + 16 {
            return Err(CoreError::msg("凭据数据损坏（长度不足）"));
        }
        let key = match self.load_existing_key()? {
            KeyLoad::Ok(key) => key,
            KeyLoad::Missing => {
                return Err(CoreError::msg("缺少凭据主密钥，无法解密已保存的凭据"));
            }
            KeyLoad::Corrupted => {
                return Err(CoreError::msg(
                    "解封凭据主密钥失败（可能切换了系统用户或密钥文件异常）；已保留原密钥文件未覆写，请重新保存 API Key",
                ));
            }
        };
        let cipher =
            Aes256Gcm::new_from_slice(key.as_ref()).map_err(|_| CoreError::msg("初始化加密器失败"))?;
        let plain = cipher
            .decrypt(Nonce::from_slice(&blob[..12]), &blob[12..])
            .map_err(|_| CoreError::msg("解密凭据失败（主密钥不匹配或数据损坏）"))?;
        let text = String::from_utf8(plain).map_err(|_| CoreError::msg("凭据内容编码无效"))?;
        Ok(Some(text))
    }

    pub fn delete(&self, name: &str) -> Result<()> {
        let _guard = self.acquire_lock();
        let mut entries = self.read_entries()?;
        if entries.remove(name).is_some() {
            self.write_entries(&entries)?;
        }
        Ok(())
    }

    /// 是否存在非空凭据。
    pub fn has(&self, name: &str) -> bool {
        matches!(self.get(name), Ok(Some(v)) if !v.trim().is_empty())
    }
}

enum KeyLoad {
    Ok(Zeroizing<[u8; 32]>),
    Missing,
    Corrupted,
}

fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        // 若文件已存在且旧权限更宽，收紧后再写入内容。
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.write_all(data)?;
        file.sync_all()?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        fs::write(path, data)?;
        Ok(())
    }
}

#[cfg(windows)]
fn wrap_master_key(key: &[u8]) -> Result<Vec<u8>> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData,
    };
    unsafe {
        let input = CRYPT_INTEGER_BLOB {
            cbData: key.len() as u32,
            pbData: key.as_ptr() as *mut u8,
        };
        let mut output = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        let ok = CryptProtectData(
            &input,
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        );
        if ok == 0 {
            return Err(CoreError::msg(format!(
                "DPAPI 封装主密钥失败：{}",
                std::io::Error::last_os_error()
            )));
        }
        if output.pbData.is_null() || output.cbData == 0 {
            return Err(CoreError::msg("DPAPI 封装主密钥返回空缓冲区"));
        }
        let data = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        LocalFree(output.pbData as *mut core::ffi::c_void);
        Ok(data)
    }
}

#[cfg(windows)]
fn unwrap_master_key(raw: &[u8]) -> Result<Option<[u8; 32]>> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptUnprotectData,
    };
    use zeroize::Zeroize;
    if raw.is_empty() {
        return Ok(None);
    }
    unsafe {
        let input = CRYPT_INTEGER_BLOB {
            cbData: raw.len() as u32,
            pbData: raw.as_ptr() as *mut u8,
        };
        let mut output = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        let ok = CryptUnprotectData(
            &input,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        );
        if ok == 0 {
            // 换了系统用户或文件被替换：当作没有主密钥，稍后重新生成
            return Ok(None);
        }
        if output.pbData.is_null() {
            return Ok(None);
        }
        if output.cbData == 0 {
            LocalFree(output.pbData as *mut core::ffi::c_void);
            return Ok(None);
        }
        let buf = std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
        let mut key = [0u8; 32];
        let ok_len = buf.len() == 32;
        if ok_len {
            key.copy_from_slice(buf);
        }
        buf.zeroize();
        LocalFree(output.pbData as *mut core::ffi::c_void);
        if !ok_len {
            return Ok(None);
        }
        Ok(Some(key))
    }
}

#[cfg(not(windows))]
fn wrap_master_key(key: &[u8]) -> Result<Vec<u8>> {
    Ok(key.to_vec())
}

#[cfg(not(windows))]
fn unwrap_master_key(raw: &[u8]) -> Result<Option<[u8; 32]>> {
    if raw.len() != 32 {
        return Ok(None);
    }
    let mut key = [0u8; 32];
    key.copy_from_slice(raw);
    Ok(Some(key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vault_roundtrip_and_delete() {
        let dir = tempfile::tempdir().unwrap();
        let vault = SecretVault::new(dir.path()).unwrap();
        assert!(!vault.has(MODEL_API_KEY));
        assert_eq!(vault.get(MODEL_API_KEY).unwrap(), None);

        vault.set(MODEL_API_KEY, "sk-test-123").unwrap();
        assert!(vault.has(MODEL_API_KEY));
        assert_eq!(
            vault.get(MODEL_API_KEY).unwrap().as_deref(),
            Some("sk-test-123")
        );

        // 密文里不应出现明文
        let entries = fs::read_to_string(dir.path().join("secrets").join("entries.json")).unwrap();
        assert!(!entries.contains("sk-test-123"));

        // 覆盖写入
        vault.set(MODEL_API_KEY, "sk-test-456").unwrap();
        assert_eq!(
            vault.get(MODEL_API_KEY).unwrap().as_deref(),
            Some("sk-test-456")
        );

        vault.delete(MODEL_API_KEY).unwrap();
        assert!(!vault.has(MODEL_API_KEY));
    }

    #[test]
    fn vault_survives_new_instance() {
        let dir = tempfile::tempdir().unwrap();
        {
            let vault = SecretVault::new(dir.path()).unwrap();
            vault.set("k", "value").unwrap();
        }
        let vault = SecretVault::new(dir.path()).unwrap();
        assert_eq!(vault.get("k").unwrap().as_deref(), Some("value"));
    }

    #[test]
    fn corrupted_master_key_is_not_overwritten_on_read_and_is_backed_up_on_write() {
        let dir = tempfile::tempdir().unwrap();
        let vault = SecretVault::new(dir.path()).unwrap();
        vault.set(MODEL_API_KEY, "sk-original").unwrap();

        let key_path = dir.path().join("secrets").join("vault.key");
        let corrupted = b"corrupted-key-payload";
        fs::write(&key_path, corrupted).unwrap();

        // 只读查询绝不能覆写现有 vault.key
        assert!(vault.get(MODEL_API_KEY).is_err());
        assert!(!vault.has(MODEL_API_KEY));
        assert_eq!(fs::read(&key_path).unwrap(), corrupted);

        // 显式写入新凭据时先备份旧密钥文件，再重建并成功加密
        vault.set(MODEL_API_KEY, "sk-new").unwrap();
        assert_eq!(
            vault.get(MODEL_API_KEY).unwrap().as_deref(),
            Some("sk-new")
        );
        let backups: Vec<_> = fs::read_dir(dir.path().join("secrets"))
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("vault.key.bak."))
            .collect();
        assert_eq!(backups.len(), 1);
        assert_eq!(fs::read(backups[0].path()).unwrap(), corrupted);
    }
}
