use std::fs;
use std::path::{Path, PathBuf};

use crate::error::CollectorError;

/// Local user-configured storage for the 32-byte WeChat database key.
///
/// Supports environment override (`WX_DB_WECHAT_KEY`) or a `0600` per-account key file
/// under `<config_dir>/keys/<account_wxid>.key`.
#[derive(Debug, Clone)]
pub struct KeyStore {
    root: PathBuf,
}

impl KeyStore {
    pub fn default_location() -> PathBuf {
        dirs::data_local_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("wx-db")
            .join("keys")
    }

    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn key_path(&self, account_wxid: &str) -> PathBuf {
        self.root.join(format!("{account_wxid}.key"))
    }

    pub fn set_hex_key(&self, account_wxid: &str, hex_key: &str) -> Result<PathBuf, CollectorError> {
        let key = parse_hex_key(hex_key)?;
        fs::create_dir_all(&self.root)?;
        set_mode_0700(&self.root)?;
        let path = self.key_path(account_wxid);
        fs::write(&path, format!("{}\n", hex::encode(key)))?;
        set_mode_0600(&path)?;
        Ok(path)
    }

    pub fn get_key(&self, account_wxid: &str) -> Result<[u8; 32], CollectorError> {
        if let Ok(env_val) = std::env::var("WX_DB_WECHAT_KEY") {
            if !env_val.trim().is_empty() {
                return parse_hex_key(&env_val);
            }
        }
        let path = self.key_path(account_wxid);
        if !path.is_file() {
            return Err(CollectorError::KeyNotConfigured(account_wxid.to_string()));
        }
        let content = fs::read_to_string(&path)?;
        parse_hex_key(&content)
    }
}

/// Parse a 64-character hex string (optional `0x` prefix) into a 32-byte key.
pub fn parse_hex_key(raw: &str) -> Result<[u8; 32], CollectorError> {
    let trimmed = raw
        .trim()
        .strip_prefix("0x")
        .or_else(|| raw.trim().strip_prefix("0X"))
        .unwrap_or_else(|| raw.trim());
    let bytes = hex::decode(trimmed)
        .map_err(|e| CollectorError::InvalidKey(format!("expected 64 hex chars: {e}")))?;
    if bytes.len() != 32 {
        return Err(CollectorError::InvalidKey(format!(
            "expected 32 bytes (64 hex chars), got {} bytes",
            bytes.len()
        )));
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Ok(out)
}

#[cfg(unix)]
fn set_mode_0700(path: &Path) -> Result<(), CollectorError> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_mode_0700(_path: &Path) -> Result<(), CollectorError> {
    Ok(())
}

#[cfg(unix)]
fn set_mode_0600(path: &Path) -> Result<(), CollectorError> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_mode_0600(_path: &Path) -> Result<(), CollectorError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_store_persists_and_parses_hex_keys() {
        let dir = tempfile::tempdir().unwrap();
        let store = KeyStore::new(dir.path().to_path_buf());
        let hex_key = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

        store.set_hex_key("wxid_demo", &format!("0x{hex_key}")).unwrap();
        let loaded = store.get_key("wxid_demo").unwrap();
        assert_eq!(hex::encode(loaded), hex_key);
    }
}
