use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use wx_store::{vacuum_db_into, AccountLayout};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupFileEntry {
    pub name: String,
    pub byte_size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupManifest {
    pub account_wxid: String,
    pub created_at: i64,
    pub files: Vec<BackupFileEntry>,
    pub skipped_disposable_search: bool,
}

/// Produce an atomic, WAL-consistent online SQLite snapshot of `evidence.db` and `core.db`
/// (skipping disposable `search/`) via `VACUUM INTO`, paired with a SHA-256 `manifest.json`.
pub fn create_online_backup(
    layout: &AccountLayout,
    account_wxid: &str,
    out_dir: &Path,
) -> std::io::Result<BackupManifest> {
    fs::create_dir_all(out_dir)?;

    let mut files = Vec::new();
    for (name, src) in [
        ("evidence.db", &layout.evidence_db),
        ("core.db", &layout.core_db),
    ] {
        if !src.is_file() {
            continue;
        }
        let dst = out_dir.join(name);
        vacuum_db_into(src, &dst)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))?;
        let (byte_size, sha256) = hash_file(&dst)?;
        files.push(BackupFileEntry {
            name: name.to_string(),
            byte_size,
            sha256,
        });
    }

    let created_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let manifest = BackupManifest {
        account_wxid: account_wxid.to_string(),
        created_at,
        files,
        skipped_disposable_search: true,
    };

    let manifest_path: PathBuf = out_dir.join("manifest.json");
    let json = serde_json::to_vec_pretty(&manifest)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
    fs::write(manifest_path, json)?;

    Ok(manifest)
}

fn hash_file(path: &Path) -> std::io::Result<(u64, String)> {
    let bytes = fs::read(path)?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    Ok((bytes.len() as u64, hex::encode(hasher.finalize())))
}
