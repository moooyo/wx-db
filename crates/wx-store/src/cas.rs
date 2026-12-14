use std::fs;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::error::StoreError;
use crate::layout::set_file_mode_0600;

/// Native SHA-256 content-addressed storage for deduplicated media files.
#[derive(Debug, Clone)]
pub struct MediaCas {
    root: PathBuf,
}

impl MediaCas {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// Compute the relative CAS path `sha256/<aa>/<bb>/<sha256>.<ext>`.
    pub fn rel_path(sha256_hex: &str, ext: &str) -> Result<String, StoreError> {
        if sha256_hex.len() != 64 || !sha256_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(StoreError::InvalidData(format!(
                "invalid sha256 hex: '{sha256_hex}'"
            )));
        }
        let clean_ext = ext.trim_start_matches('.');
        let suffix = if clean_ext.is_empty() {
            String::new()
        } else {
            format!(".{clean_ext}")
        };
        Ok(format!(
            "sha256/{}/{}/{}{}",
            &sha256_hex[0..2],
            &sha256_hex[2..4],
            sha256_hex,
            suffix
        ))
    }

    pub fn abs_path(&self, rel_path: &str) -> PathBuf {
        self.root.join(rel_path)
    }

    /// Store bytes atomically, returning `(sha256_hex, rel_path, newly_written)`.
    pub fn put_bytes(&self, data: &[u8], ext: &str) -> Result<(String, String, bool), StoreError> {
        let mut hasher = Sha256::new();
        hasher.update(data);
        let sha256_hex = hex::encode(hasher.finalize());
        let rel = Self::rel_path(&sha256_hex, ext)?;
        let target = self.abs_path(&rel);

        if target.exists() {
            return Ok((sha256_hex, rel, false));
        }

        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }

        let tmp = target.with_extension("tmp");
        fs::write(&tmp, data)?;
        set_file_mode_0600(&tmp)?;
        fs::rename(&tmp, &target)?;
        Ok((sha256_hex, rel, true))
    }

    pub fn exists(&self, rel_path: &str) -> bool {
        self.abs_path(rel_path).is_file()
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cas_deduplicates_identical_payloads() {
        let dir = tempfile::tempdir().unwrap();
        let cas = MediaCas::new(dir.path().to_path_buf());

        let (h1, p1, created1) = cas.put_bytes(b"invoice-bytes", "jpg").unwrap();
        let (h2, p2, created2) = cas.put_bytes(b"invoice-bytes", "jpg").unwrap();

        assert_eq!(h1, h2);
        assert_eq!(p1, p2);
        assert!(created1);
        assert!(!created2);
        assert!(cas.exists(&p1));
    }
}
