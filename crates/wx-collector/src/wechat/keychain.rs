//! macOS Keychain & environment variable key storage (zero SIP disabling or injection).
use std::env;
#[cfg(target_os = "macos")]
use std::{
    io::Write,
    process::{Command, Stdio},
};

use anyhow::{bail, ensure, Context, Result};

const KEYCHAIN_SERVICE: &str = "wx-db.wechat-key";
const SYNC_TOKEN_SERVICE: &str = "wx-db.sync-token";
const SYNC_TOKEN_ACCOUNT: &str = "default";
/// Anchored absolute path to Apple's Keychain CLI so PATH entries can never hijack secrets.
const SECURITY_CLI_PATH: &str = "/usr/bin/security";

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

fn format_security_arg(arg: &str) -> Result<String> {
    ensure!(
        !arg.contains(['\r', '\n', '\0']),
        "Keychain argument must not contain control characters (CR, LF, or NUL)"
    );
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    for ch in arg.chars() {
        if matches!(ch, '"' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('"');
    Ok(out)
}

/// Store the user-supplied 64-hex WeChat database key in macOS Keychain.
/// Uses `security -i` over stdin so the key never appears in process `argv`.
pub fn store_key(account: &str, hex_str: &str) -> Result<()> {
    let _ = parse_raw_key(hex_str)?;
    let acct = validate_account_name(account)?;
    #[cfg(target_os = "macos")]
    {
        let cmd_line = format!(
            "add-generic-password -U -s {} -a {} -w {}",
            format_security_arg(KEYCHAIN_SERVICE)?,
            format_security_arg(acct)?,
            format_security_arg(hex_str.trim())?,
        );
        let mut child = Command::new(SECURITY_CLI_PATH)
            .arg("-i")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .context("failed to invoke macOS `/usr/bin/security` CLI")?;
        {
            let mut stdin = child
                .stdin
                .take()
                .context("failed to open stdin for `/usr/bin/security -i`")?;
            writeln!(stdin, "{cmd_line}")?;
        }
        let out = child
            .wait_with_output()
            .context("failed to wait for macOS `/usr/bin/security` CLI")?;
        ensure!(
            out.status.success(),
            "macOS Keychain `/usr/bin/security -i` exited with {}",
            out.status
        );
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (KEYCHAIN_SERVICE, SECURITY_CLI_PATH, acct, format_security_arg);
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
        let out = Command::new(SECURITY_CLI_PATH)
            .args([
                "find-generic-password",
                "-w",
                "-s",
                KEYCHAIN_SERVICE,
                "-a",
                acct,
            ])
            .output()
            .context("failed to invoke macOS `/usr/bin/security` CLI")?;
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
        let _ = (KEYCHAIN_SERVICE, SECURITY_CLI_PATH, acct);
        bail!("set WX_DB_WECHAT_KEY environment variable on non-macOS hosts");
    }
}

/// Store the HTTP sync bearer token (`WX_DB_SYNC_TOKEN`) in macOS Keychain via `security -i`
/// so the secret never appears in process `argv`.
pub fn store_sync_token(token: &str) -> Result<()> {
    let trimmed = token.trim();
    ensure!(!trimmed.is_empty(), "sync token must not be empty");
    let quoted_token = format_security_arg(trimmed)?;
    #[cfg(target_os = "macos")]
    {
        let cmd_line = format!(
            "add-generic-password -U -s {} -a {} -w {quoted_token}",
            format_security_arg(SYNC_TOKEN_SERVICE)?,
            format_security_arg(SYNC_TOKEN_ACCOUNT)?,
        );
        let mut child = Command::new(SECURITY_CLI_PATH)
            .arg("-i")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .context("failed to invoke macOS `/usr/bin/security` CLI")?;
        {
            let mut stdin = child
                .stdin
                .take()
                .context("failed to open stdin for `/usr/bin/security -i`")?;
            writeln!(stdin, "{cmd_line}")?;
        }
        let out = child
            .wait_with_output()
            .context("failed to wait for macOS `/usr/bin/security` CLI")?;
        ensure!(
            out.status.success(),
            "macOS Keychain `/usr/bin/security -i` exited with {}",
            out.status
        );
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (
            SYNC_TOKEN_SERVICE,
            SYNC_TOKEN_ACCOUNT,
            SECURITY_CLI_PATH,
            quoted_token,
        );
        bail!("Keychain storage is only supported on macOS; set WX_DB_SYNC_TOKEN env var instead");
    }
}

/// Resolve the HTTP sync token from explicit CLI arg, `WX_DB_SYNC_TOKEN` env var, or macOS
/// Keychain (`wx-db.sync-token`). Returns `Ok(String::new())` if none is configured (allowed
/// for local `--no-auth` servers; authenticated servers will return 401).
pub fn resolve_sync_token(cli_token: Option<&str>) -> String {
    if let Some(t) = cli_token.map(str::trim).filter(|t| !t.is_empty()) {
        return t.to_string();
    }
    if let Ok(t) = env::var("WX_DB_SYNC_TOKEN") {
        let trimmed = t.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = Command::new(SECURITY_CLI_PATH)
            .args([
                "find-generic-password",
                "-w",
                "-s",
                SYNC_TOKEN_SERVICE,
                "-a",
                SYNC_TOKEN_ACCOUNT,
            ])
            .output()
        {
            if out.status.success() {
                if let Ok(s) = String::from_utf8(out.stdout) {
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        return trimmed.to_string();
                    }
                }
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (SYNC_TOKEN_SERVICE, SYNC_TOKEN_ACCOUNT, SECURITY_CLI_PATH);
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_security_arg_quotes_and_rejects_control_chars() {
        assert_eq!(
            format_security_arg("tok with \"quotes\" and \\slash").unwrap(),
            "\"tok with \\\"quotes\\\" and \\\\slash\""
        );
        assert!(format_security_arg("line1\nline2").is_err());
        assert!(format_security_arg("line1\rline2").is_err());
        assert!(format_security_arg("bad\0nul").is_err());
    }

    #[test]
    fn security_cli_path_is_anchored() {
        assert_eq!(SECURITY_CLI_PATH, "/usr/bin/security");
    }
}
