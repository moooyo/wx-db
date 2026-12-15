//! macOS Keychain & environment variable key storage (zero SIP disabling or injection).
use std::env;
#[cfg(target_os = "macos")]
use std::process::Command;

use anyhow::{bail, ensure, Context, Result};

const KEYCHAIN_SERVICE: &str = "wx-db.wechat-key";

/// Parse a 64-character hexadecimal string into a 32-byte WeChat SQLCipher raw key.
pub fn parse_raw_key(hex_str: &str) -> Result<[u8; 32]> {
    let trimmed = hex_str.trim();
    ensure!(
        trimmed.len() == 64,
        "WeChat raw key must be 64 hex characters (32 bytes), got {} chars",
        trimmed.len()
    );
    let bytes = hex::decode(trimmed).context("WeChat raw key is not valid hexadecimal")?;
    let arr: [u8; 32] = bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("expected 32-byte key"))?;
    Ok(arr)
}

/// Store the user-supplied 64-hex WeChat database key in macOS Keychain.
pub fn store_key(account: &str, hex_str: &str) -> Result<()> {
    let _ = parse_raw_key(hex_str)?;
    ensure!(!account.trim().is_empty(), "account name must not be empty");
    #[cfg(target_os = "macos")]
    {
        let status = Command::new("security")
            .args([
                "add-generic-password",
                "-U",
                "-s",
                KEYCHAIN_SERVICE,
                "-a",
                account.trim(),
                "-w",
                hex_str.trim(),
            ])
            .status()
            .context("failed to invoke macOS `security` CLI")?;
        ensure!(
            status.success(),
            "macOS Keychain `security add-generic-password` exited with {status}"
        );
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (KEYCHAIN_SERVICE, account);
        bail!("Keychain storage is only supported on macOS; set WX_DB_WECHAT_KEY env var instead");
    }
}

/// Load the 32-byte WeChat database key from `WX_DB_WECHAT_KEY` (if set) or macOS Keychain.
pub fn load_key(account: &str) -> Result<[u8; 32]> {
    if let Ok(env_key) = env::var("WX_DB_WECHAT_KEY") {
        if !env_key.trim().is_empty() {
            return parse_raw_key(&env_key);
        }
    }
    #[cfg(target_os = "macos")]
    {
        let out = Command::new("security")
            .args([
                "find-generic-password",
                "-w",
                "-s",
                KEYCHAIN_SERVICE,
                "-a",
                account.trim(),
            ])
            .output()
            .context("failed to invoke macOS `security` CLI")?;
        if !out.status.success() {
            bail!(
                "WeChat key not found in macOS Keychain for account {:?} (run `wx-db wechat key-set --account {}` or set WX_DB_WECHAT_KEY)",
                account,
                account
            );
        }
        let hex_str =
            String::from_utf8(out.stdout).context("non-UTF-8 key returned from macOS Keychain")?;
        parse_raw_key(&hex_str)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (KEYCHAIN_SERVICE, account);
        bail!("set WX_DB_WECHAT_KEY environment variable on non-macOS hosts");
    }
}
