use std::fs;
use std::path::{Path, PathBuf};

use crate::error::StoreError;

/// On-disk 3+1 storage layout for a single WeChat account.
#[derive(Debug, Clone)]
pub struct AccountLayout {
    pub root: PathBuf,
    pub evidence_db: PathBuf,
    pub core_db: PathBuf,
    pub search_dir: PathBuf,
    pub media_dir: PathBuf,
    pub backups_dir: PathBuf,
}

impl AccountLayout {
    pub fn for_account(data_dir: &Path, account_wxid: &str) -> Self {
        let root = data_dir.join("accounts").join(account_wxid);
        Self {
            evidence_db: root.join("evidence.db"),
            core_db: root.join("core.db"),
            search_dir: root.join("search"),
            media_dir: root.join("media"),
            backups_dir: root.join("backups"),
            root,
        }
    }

    /// Create all directories, enforce `0700` on Unix, and drop `.metadata_never_index`
    /// to prevent macOS Spotlight from indexing private archives.
    pub fn ensure_initialized(&self) -> Result<(), StoreError> {
        for dir in [
            &self.root,
            &self.search_dir,
            &self.media_dir,
            &self.backups_dir,
        ] {
            fs::create_dir_all(dir)?;
            set_dir_mode_0700(dir)?;
        }

        let no_index = self.root.join(".metadata_never_index");
        if !no_index.exists() {
            fs::write(&no_index, b"")?;
        }
        Ok(())
    }
}

#[cfg(unix)]
pub(crate) fn set_dir_mode_0700(path: &Path) -> Result<(), StoreError> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn set_dir_mode_0700(_path: &Path) -> Result<(), StoreError> {
    Ok(())
}

#[cfg(unix)]
pub(crate) fn set_file_mode_0600(path: &Path) -> Result<(), StoreError> {
    use std::os::unix::fs::PermissionsExt;
    if path.exists() {
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn set_file_mode_0600(_path: &Path) -> Result<(), StoreError> {
    Ok(())
}
