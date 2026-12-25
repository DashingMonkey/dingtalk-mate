//! 钉钉本地数据库解密：密钥派生、AES-128-ECB 页面解密、WAL 帧解密与校验和重建。
//!
//! 算法对齐 `qqshow/dingtalk-agent`（MIT）的 `internal/decrypt`：
//! - V3（`<hash>_v3`）：`md5(pbkdf2_hmac_sha1(uid + salt, "666DingT", 1000, 32))` 的十六进制前 16 个字符；
//! - V2（`<uid>_v2`）：`md5(uid)` 的十六进制前 16 个字符；
//! - 每个 4096 字节的 SQLite 页用 AES-128-ECB 逐块解密。

use std::{
    fs,
    io::{BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
};

use aes::cipher::{BlockDecrypt, KeyInit, generic_array::GenericArray};
use base64::Engine as _;
use md5::{Digest as _, Md5};
use sha1::Sha1;
use zeroize::Zeroizing;

use crate::error::{CoreError, Result};

pub const PAGE_SIZE: usize = 4096;
const WAL_HEADER_SIZE: usize = 32;
const WAL_FRAME_HEADER_SIZE: usize = 24;
const PBKDF2_ITERATIONS: u32 = 1000;
const PBKDF2_KEY_LEN: usize = 32;
const PBKDF2_SALT: &[u8] = b"666DingT"; // "666DingTalk888" 的前 8 字节

pub const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";

/// 给路径追加后缀（用于 `dingtalk.db` → `dingtalk.db-wal`）。
pub fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

pub fn is_v2(account_dir: &Path) -> bool {
    account_dir
        .file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.to_ascii_lowercase().ends_with("_v2"))
        .unwrap_or(false)
}

/// 读取 `<账户目录>/user_config`（base64 JSON）里的 salt。
pub fn load_salt(account_dir: &Path) -> Result<String> {
    let p = account_dir.join("user_config");
    let raw = fs::read_to_string(&p)
        .map_err(|e| CoreError::msg(format!("读取 V3 user_config 失败（{}）：{e}", p.display())))?;
    let compact: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(compact.as_bytes())
        .map_err(|e| CoreError::msg(format!("解码 V3 user_config 失败：{e}")))?;
    let value: serde_json::Value = serde_json::from_slice(&decoded)
        .map_err(|e| CoreError::msg(format!("解析 V3 user_config 失败：{e}")))?;
    let salt = match value.get("salt") {
        Some(serde_json::Value::String(s)) => s.trim().to_string(),
        Some(serde_json::Value::Number(n)) => n.to_string(),
        _ => String::new(),
    };
    if salt.is_empty() {
        return Err(CoreError::msg("V3 user_config 中没有 salt 字段"));
    }
    Ok(salt)
}

/// V3 密钥派生：`md5(pbkdf2_sha1(uid + salt, "666DingT", 1000, 32))` 十六进制前 16 个 ASCII 字符。
pub fn derive_key_v3(uid: &str, salt: &str) -> [u8; 16] {
    let mut dk = Zeroizing::new([0u8; PBKDF2_KEY_LEN]);
    let password = Zeroizing::new(format!("{uid}{salt}"));
    pbkdf2::pbkdf2_hmac::<Sha1>(
        password.as_bytes(),
        PBKDF2_SALT,
        PBKDF2_ITERATIONS,
        &mut *dk,
    );
    let digest = Md5::digest(*dk);
    let hex = Zeroizing::new(hex::encode(digest));
    let mut key = [0u8; 16];
    key.copy_from_slice(&hex.as_bytes()[..16]);
    key
}

/// V2 密钥派生：`md5(uid)` 十六进制前 16 个 ASCII 字符。
pub fn derive_key_v2(uid: &str) -> [u8; 16] {
    let digest = Md5::digest(uid.as_bytes());
    let hex = Zeroizing::new(hex::encode(digest));
    let mut key = [0u8; 16];
    key.copy_from_slice(&hex.as_bytes()[..16]);
    key
}

/// 按账户目录版本派生密钥。
pub fn key_for(account_dir: &Path, uid: &str) -> Result<[u8; 16]> {
    if is_v2(account_dir) {
        Ok(derive_key_v2(uid))
    } else {
        let salt = load_salt(account_dir)?;
        Ok(derive_key_v3(uid, &salt))
    }
}

/// 用 uid 尝试解密数据库第一页的前 16 字节，判断密钥是否正确。
pub fn check_key(account_dir: &Path, uid: &str) -> bool {
    let Ok(key) = key_for(account_dir, uid).map(Zeroizing::new) else {
        return false;
    };
    let db = account_dir.join("DBFiles").join("dingtalk.db");
    let Ok(mut f) = fs::File::open(db) else {
        return false;
    };
    let mut buf = [0u8; 16];
    if f.read_exact(&mut buf).is_err() {
        return false;
    }
    decrypt_block_in_place(&key, &mut buf);
    buf == *SQLITE_MAGIC
}

fn decrypt_block_in_place(key: &[u8; 16], buf: &mut [u8; 16]) {
    let cipher = aes::Aes128::new(GenericArray::from_slice(key));
    cipher.decrypt_block(GenericArray::from_mut_slice(buf));
}

fn ecb_decrypt_with_cipher(cipher: &aes::Aes128, data: &mut [u8]) {
    for chunk in data.as_chunks_mut::<16>().0 {
        cipher.decrypt_block(GenericArray::from_mut_slice(chunk));
    }
}

/// 明文解密产物属敏感数据：使用 `create_new(true)` 杜绝跟随已有符号链接，Unix 下以 0600 创建。
fn create_private_file(path: &Path) -> Result<fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        Ok(file)
    }
    #[cfg(not(unix))]
    {
        Ok(fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?)
    }
}

/// 逐页解密整个数据库文件到 `dst`。不足一页的尾部原样拷贝。
pub fn decrypt_pages(src: &Path, dst: &Path, key: &[u8; 16]) -> Result<()> {
    let input = fs::File::open(src)?;
    let output = create_private_file(dst)?;
    let mut reader = BufReader::with_capacity(1 << 20, input);
    let mut writer = BufWriter::with_capacity(1 << 20, output);
    let cipher = aes::Aes128::new(GenericArray::from_slice(key));
    let mut page = vec![0u8; PAGE_SIZE];
    loop {
        let mut filled = 0;
        while filled < PAGE_SIZE {
            match reader.read(&mut page[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }
        }
        if filled == 0 {
            break;
        }
        if filled == PAGE_SIZE {
            ecb_decrypt_with_cipher(&cipher, &mut page);
        } else {
            let full_blocks = (filled / 16) * 16;
            ecb_decrypt_with_cipher(&cipher, &mut page[..full_blocks]);
        }
        writer.write_all(&page[..filled])?;
        if filled < PAGE_SIZE {
            break;
        }
    }
    writer.flush()?;
    Ok(())
}

fn wal_checksum(data: &[u8], big_endian: bool, mut s0: u32, mut s1: u32) -> (u32, u32) {
    for chunk in data.as_chunks::<8>().0 {
        let (a, b) = if big_endian {
            (
                u32::from_be_bytes(chunk[..4].try_into().unwrap()),
                u32::from_be_bytes(chunk[4..].try_into().unwrap()),
            )
        } else {
            (
                u32::from_le_bytes(chunk[..4].try_into().unwrap()),
                u32::from_le_bytes(chunk[4..].try_into().unwrap()),
            )
        };
        s0 = s0.wrapping_add(a).wrapping_add(s1);
        s1 = s1.wrapping_add(b).wrapping_add(s0);
    }
    (s0, s1)
}

/// 解密 WAL 的每一帧并重算校验和链，输出 SQLite 可接受的明文 WAL。
/// 返回实际写入的帧数；截断的帧（拷贝时正在写）会被忽略。
pub fn decrypt_wal(src: &Path, dst: &Path, key: &[u8; 16]) -> Result<usize> {
    let input = fs::File::open(src)?;
    let mut reader = BufReader::with_capacity(1 << 20, input);
    let mut header = [0u8; WAL_HEADER_SIZE];
    if let Err(e) = reader.read_exact(&mut header) {
        return Err(CoreError::msg(format!("读取 WAL 头失败：{e}")));
    }
    let magic = u32::from_be_bytes(header[..4].try_into().unwrap());
    let big_endian = match magic {
        0x377F_0682 => false,
        0x377F_0683 => true,
        other => return Err(CoreError::msg(format!("不支持的 WAL 魔数 0x{other:08x}"))),
    };
    let mut page_size = u32::from_be_bytes(header[8..12].try_into().unwrap()) as usize;
    if page_size == 1 {
        page_size = 65536;
    }
    if !(512..=65536).contains(&page_size) || !page_size.is_power_of_two() {
        return Err(CoreError::msg(format!("非法的 WAL 页大小 {page_size}")));
    }

    let header_salt = &header[16..24];
    let (hdr_s0, hdr_s1) = wal_checksum(&header[..24], big_endian, 0, 0);
    let stored_hdr_s0 = u32::from_be_bytes(header[24..28].try_into().unwrap());
    let stored_hdr_s1 = u32::from_be_bytes(header[28..32].try_into().unwrap());
    if (hdr_s0, hdr_s1) != (stored_hdr_s0, stored_hdr_s1) {
        return Err(CoreError::msg(
            "WAL 头校验和不匹配（源库可能正在写入，将重试）",
        ));
    }

    let output = create_private_file(dst)?;
    let mut writer = BufWriter::with_capacity(1 << 20, output);
    writer.write_all(&header)?;

    let (mut enc_s0, mut enc_s1) = (hdr_s0, hdr_s1);
    let (mut plain_s0, mut plain_s1) = (hdr_s0, hdr_s1);
    // 兼容两种加密层位置：SQLite codec（密文页参与校验和）或 VFS 层（明文页参与校验和），
    // 首帧锁定制式后全链严格校验，杜绝为半写损坏帧伪造合法校验和。
    let mut ciphertext_checksum_mode: Option<bool> = None;
    let cipher = aes::Aes128::new(GenericArray::from_slice(key));
    let mut frame_header = [0u8; WAL_FRAME_HEADER_SIZE];
    let mut page = vec![0u8; page_size];
    let mut frames = 0usize;

    loop {
        if reader.read_exact(&mut frame_header).is_err() {
            break; // EOF 或截断的帧头
        }
        // SQLite WAL 规范：checkpoint 重启 WAL 但未截断文件时，尾部旧帧 salt 与 WAL 头不一致，
        // 遇到首帧不匹配即视为有效帧末尾，防止把过期页纳入校验和链回放。
        if &frame_header[8..16] != header_salt {
            break;
        }
        if reader.read_exact(&mut page).is_err() {
            // 拷贝时正在写入的不完整帧，忽略
            break;
        }
        let stored_s0 = u32::from_be_bytes(frame_header[16..20].try_into().unwrap());
        let stored_s1 = u32::from_be_bytes(frame_header[20..24].try_into().unwrap());

        let (e0, e1) = wal_checksum(&frame_header[..8], big_endian, enc_s0, enc_s1);
        let (cand_enc_s0, cand_enc_s1) = wal_checksum(&page, big_endian, e0, e1);

        for chunk in page.as_chunks_mut::<16>().0 {
            cipher.decrypt_block(GenericArray::from_mut_slice(chunk));
        }

        let (p0, p1) = wal_checksum(&frame_header[..8], big_endian, plain_s0, plain_s1);
        let (cand_plain_s0, cand_plain_s1) = wal_checksum(&page, big_endian, p0, p1);

        let checksum_ok = match ciphertext_checksum_mode {
            Some(true) => (cand_enc_s0, cand_enc_s1) == (stored_s0, stored_s1),
            Some(false) => (cand_plain_s0, cand_plain_s1) == (stored_s0, stored_s1),
            None => {
                if (cand_enc_s0, cand_enc_s1) == (stored_s0, stored_s1) {
                    ciphertext_checksum_mode = Some(true);
                    true
                } else if (cand_plain_s0, cand_plain_s1) == (stored_s0, stored_s1) {
                    ciphertext_checksum_mode = Some(false);
                    true
                } else {
                    false
                }
            }
        };
        if !checksum_ok {
            // 半写/损坏帧或旧 WAL 尾帧：立即截停，绝不伪造校验和合入快照
            break;
        }

        enc_s0 = cand_enc_s0;
        enc_s1 = cand_enc_s1;
        plain_s0 = cand_plain_s0;
        plain_s1 = cand_plain_s1;
        frame_header[16..20].copy_from_slice(&plain_s0.to_be_bytes());
        frame_header[20..24].copy_from_slice(&plain_s1.to_be_bytes());
        writer.write_all(&frame_header)?;
        writer.write_all(&page)?;
        frames += 1;
    }
    writer.flush()?;
    Ok(frames)
}

fn file_signature(path: &Path) -> String {
    match fs::metadata(path) {
        Ok(meta) => {
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis())
                .unwrap_or(0);
            format!("{}:{}", meta.len(), mtime)
        }
        Err(_) => "0:0".into(),
    }
}

/// 钉钉源文件指纹：主库与 WAL 的大小、修改时间。
pub fn fingerprint_source(db_path: &Path) -> String {
    let wal = append_suffix(db_path, "-wal");
    format!("{}|{}", file_signature(db_path), file_signature(&wal))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derive_key_matches_reference_vector() {
        // 用 Python hashlib 独立计算的向量
        let key = derive_key_v3("1234567890", "6fba016574f53d898b8e5fdc9352ff15");
        assert_eq!(std::str::from_utf8(&key).unwrap(), "2ccb0eaa9c96c8d1");
    }

    #[test]
    fn derive_key_v2_matches_reference_vector() {
        let key = derive_key_v2("1234567890");
        assert_eq!(std::str::from_utf8(&key).unwrap(), "e807f1fcf82d132f");
    }

    #[test]
    fn encrypt_decrypt_pages_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("plain.db");
        // 两页 + 尾部 100 字节
        let total = PAGE_SIZE * 2 + 100;
        let mut data: Vec<u8> = (0..total).map(|i| (i * 31 + 7) as u8).collect();
        // 让前 16 字节是 SQLite magic，便于 check
        data[..16].copy_from_slice(SQLITE_MAGIC);
        fs::write(&plain, &data).unwrap();

        let key = *b"0123456789abcdef";
        let cipher = aes::Aes128::new(GenericArray::from_slice(&key));
        let mut encrypted = data.clone();
        for page in encrypted.chunks_mut(PAGE_SIZE) {
            let full = (page.len() / 16) * 16;
            for chunk in page[..full].as_chunks_mut::<16>().0 {
                use aes::cipher::BlockEncrypt;
                cipher.encrypt_block(GenericArray::from_mut_slice(chunk));
            }
        }
        let enc_path = dir.path().join("enc.db");
        fs::write(&enc_path, &encrypted).unwrap();
        let out = dir.path().join("out.db");
        decrypt_pages(&enc_path, &out, &key).unwrap();
        assert_eq!(fs::read(&out).unwrap(), data);
    }

    #[test]
    fn wal_checksum_is_order_sensitive() {
        let data = [1u8, 0, 0, 0, 2, 0, 0, 0];
        let (a0, a1) = wal_checksum(&data, false, 0, 0);
        let (b0, b1) = wal_checksum(&data, true, 0, 0);
        assert_ne!((a0, a1), (b0, b1));
    }

    #[test]
    fn decrypt_wal_rejects_illegal_page_size_before_allocating() {
        let dir = tempfile::tempdir().unwrap();
        let wal_src = dir.path().join("bad-wal");
        let out = dir.path().join("out-wal");
        let mut header = [0u8; WAL_HEADER_SIZE];
        header[..4].copy_from_slice(&0x377F_0682u32.to_be_bytes());
        header[8..12].copy_from_slice(&0xFFFF_FFF0u32.to_be_bytes());
        fs::write(&wal_src, header).unwrap();
        let err = decrypt_wal(&wal_src, &out, &[0u8; 16]).unwrap_err();
        assert!(err.to_string().contains("非法的 WAL 页大小"));
        assert!(!out.exists(), "非法页大小不应创建输出文件");
    }

    #[test]
    fn decrypt_wal_stops_at_mismatched_salt_frame() {
        let dir = tempfile::tempdir().unwrap();
        let wal_src = dir.path().join("wal-src");
        let wal_out = dir.path().join("wal-out");
        let page_size = 512usize;
        let mut raw = Vec::new();
        let mut header = [0u8; WAL_HEADER_SIZE];
        header[..4].copy_from_slice(&0x377F_0682u32.to_be_bytes());
        header[8..12].copy_from_slice(&(page_size as u32).to_be_bytes());
        header[16..24].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        let (h0, h1) = wal_checksum(&header[..24], false, 0, 0);
        header[24..28].copy_from_slice(&h0.to_be_bytes());
        header[28..32].copy_from_slice(&h1.to_be_bytes());
        raw.extend_from_slice(&header);

        // 第 1 帧：salt 与密文校验和均合法，应正常输出
        let mut f1 = [0u8; WAL_FRAME_HEADER_SIZE];
        f1[0..4].copy_from_slice(&1u32.to_be_bytes());
        f1[8..16].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        let page1 = vec![0x11u8; page_size];
        let (c0, c1) = wal_checksum(&f1[..8], false, h0, h1);
        let (c0, c1) = wal_checksum(&page1, false, c0, c1);
        f1[16..20].copy_from_slice(&c0.to_be_bytes());
        f1[20..24].copy_from_slice(&c1.to_be_bytes());
        raw.extend_from_slice(&f1);
        raw.extend_from_slice(&page1);

        // 第 2 帧：旧 checkpoint 残留帧，salt 不匹配，应立即停止
        let mut f2 = [0u8; WAL_FRAME_HEADER_SIZE];
        f2[0..4].copy_from_slice(&2u32.to_be_bytes());
        f2[8..16].copy_from_slice(&[9, 9, 9, 9, 9, 9, 9, 9]);
        raw.extend_from_slice(&f2);
        raw.extend_from_slice(&vec![0x22u8; page_size]);

        fs::write(&wal_src, &raw).unwrap();
        let frames = decrypt_wal(&wal_src, &wal_out, &[0u8; 16]).unwrap();
        assert_eq!(frames, 1, "遇到 salt 不匹配的残留旧帧应立刻停止");
        assert_eq!(
            fs::metadata(&wal_out).unwrap().len() as usize,
            WAL_HEADER_SIZE + WAL_FRAME_HEADER_SIZE + page_size
        );
    }

    #[test]
    fn decrypt_wal_rejects_bad_header_and_corrupted_frame_checksum() {
        let dir = tempfile::tempdir().unwrap();
        let page_size = 512usize;

        // 1) WAL 头校验和损坏必须报错且不生成输出文件
        let bad_hdr_src = dir.path().join("bad-hdr-wal");
        let bad_hdr_out = dir.path().join("bad-hdr-out");
        let mut bad_hdr = [0u8; WAL_HEADER_SIZE];
        bad_hdr[..4].copy_from_slice(&0x377F_0682u32.to_be_bytes());
        bad_hdr[8..12].copy_from_slice(&(page_size as u32).to_be_bytes());
        bad_hdr[16..24].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        bad_hdr[24..32].copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF, 0, 0, 0, 0]);
        fs::write(&bad_hdr_src, bad_hdr).unwrap();
        let err = decrypt_wal(&bad_hdr_src, &bad_hdr_out, &[0u8; 16]).unwrap_err();
        assert!(err.to_string().contains("WAL 头校验和"));
        assert!(!bad_hdr_out.exists());

        // 2) 第 2 帧校验和损坏（模拟并发半写脏页）必须停在第 1 帧，不伪造校验和
        let bad_frame_src = dir.path().join("bad-frame-wal");
        let bad_frame_out = dir.path().join("bad-frame-out");
        let mut raw = Vec::new();
        let mut header = [0u8; WAL_HEADER_SIZE];
        header[..4].copy_from_slice(&0x377F_0682u32.to_be_bytes());
        header[8..12].copy_from_slice(&(page_size as u32).to_be_bytes());
        header[16..24].copy_from_slice(&[3, 4, 5, 6, 7, 8, 9, 10]);
        let (h0, h1) = wal_checksum(&header[..24], false, 0, 0);
        header[24..28].copy_from_slice(&h0.to_be_bytes());
        header[28..32].copy_from_slice(&h1.to_be_bytes());
        raw.extend_from_slice(&header);

        let mut f1 = [0u8; WAL_FRAME_HEADER_SIZE];
        f1[0..4].copy_from_slice(&1u32.to_be_bytes());
        f1[8..16].copy_from_slice(&[3, 4, 5, 6, 7, 8, 9, 10]);
        let page1 = vec![0x33u8; page_size];
        let (c0, c1) = wal_checksum(&f1[..8], false, h0, h1);
        let (c0, c1) = wal_checksum(&page1, false, c0, c1);
        f1[16..20].copy_from_slice(&c0.to_be_bytes());
        f1[20..24].copy_from_slice(&c1.to_be_bytes());
        raw.extend_from_slice(&f1);
        raw.extend_from_slice(&page1);

        let mut f2 = [0u8; WAL_FRAME_HEADER_SIZE];
        f2[0..4].copy_from_slice(&2u32.to_be_bytes());
        f2[8..16].copy_from_slice(&[3, 4, 5, 6, 7, 8, 9, 10]);
        // 故意写入错误校验和模拟半写帧
        f2[16..24].copy_from_slice(&[0xBA, 0xAD, 0xF0, 0x0D, 0x12, 0x34, 0x56, 0x78]);
        raw.extend_from_slice(&f2);
        raw.extend_from_slice(&vec![0x44u8; page_size]);

        fs::write(&bad_frame_src, &raw).unwrap();
        let frames = decrypt_wal(&bad_frame_src, &bad_frame_out, &[0u8; 16]).unwrap();
        assert_eq!(frames, 1, "半写/校验和损坏帧不得合入输出 WAL");
    }
}
