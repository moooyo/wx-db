//! macOS Keychain & environment variable key storage (zero SIP disabling or injection).
use std::env;
#[cfg(target_os = "macos")]
use std::{
    io::Write,
    process::{Command, Stdio},
};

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

fn validate_account_name(account: &str) -> Result<&str> {
    let trimmed = account.trim();
    ensure!(!trimmed.is_empty(), "account name must not be empty");
    ensure!(
        trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '@')),
        "account name contains invalid characters"
    );
    Ok(trimmed)
}

/// Store the user-supplied 64-hex WeChat database key in macOS Keychain.
/// Uses `security -i` over stdin so the key never appears in process `argv`.
pub fn store_key(account: &str, hex_str: &str) -> Result<()> {
    let _ = parse_raw_key(hex_str)?;
    let acct = validate_account_name(account)?;
    #[cfg(target_os = "macos")]
    {
        let mut child = Command::new("security")
            .arg("-i")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .context("failed to invoke macOS `security` CLI")?;
        {
            let mut stdin = child
                .stdin
                .take()
                .context("failed to open stdin for `security -i`")?;
            writeln!(
                stdin,
                "add-generic-password -U -s {KEYCHAIN_SERVICE} -a {acct} -w {}",
                hex_str.trim()
            )?;
        }
        let out = child
            .wait_with_output()
            .context("failed to wait for macOS `security` CLI")?;
        ensure!(
            out.status.success(),
            "macOS Keychain `security -i` exited with {}",
            out.status
        );
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (KEYCHAIN_SERVICE, acct);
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
    let acct = validate_account_name(account)?;
    #[cfg(target_os = "macos")]
    {
        let out = Command::new("security")
            .args([
                "find-generic-password",
                "-w",
                "-s",
                KEYCHAIN_SERVICE,
                "-a",
                acct,
            ])
            .output()
            .context("failed to invoke macOS `security` CLI")?;
        if !out.status.success() {
            bail!(
                "WeChat key not found in macOS Keychain for account {:?} (run `wx-db wechat key-set --account {}` or set WX_DB_WECHAT_KEY)",
                acct,
                acct
            );
        }
        let hex_str =
            String::from_utf8(out.stdout).context("non-UTF-8 key returned from macOS Keychain")?;
        parse_raw_key(&hex_str)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (KEYCHAIN_SERVICE, acct);
        bail!("set WX_DB_WECHAT_KEY environment variable on non-macOS hosts");
    }
}
