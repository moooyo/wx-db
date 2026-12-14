use std::sync::OnceLock;

use regex::Regex;

/// Built-in privacy redaction middleware for MCP / Agent responses.
///
/// Masks SMS verification codes, bank card numbers, Chinese resident ID numbers,
/// and common secret/API token patterns before returning chat snippets to an LLM.
pub fn redact_sensitive_text(input: &str) -> String {
    static RE_SMS_CODE: OnceLock<Regex> = OnceLock::new();
    static RE_ID_CARD: OnceLock<Regex> = OnceLock::new();
    static RE_BANK_CARD: OnceLock<Regex> = OnceLock::new();
    static RE_API_SECRET: OnceLock<Regex> = OnceLock::new();

    let sms = RE_SMS_CODE.get_or_init(|| {
        Regex::new(r"(?i)(验证码|校验码|动态码|otp|code)([：:\s是为]{0,4})(\d{4,8})").unwrap()
    });
    let id_card = RE_ID_CARD
        .get_or_init(|| Regex::new(r"\b[1-9]\d{5}(19|20)\d{2}(0[1-9]|1[0-2])(0[1-9]|[12]\d|3[01])\d{3}[\dXx]\b").unwrap());
    let bank = RE_BANK_CARD
        .get_or_init(|| Regex::new(r"\b\d{4}[-\s]?\d{4}[-\s]?\d{4}[-\s]?\d{4,7}\b").unwrap());
    let secret = RE_API_SECRET
        .get_or_init(|| Regex::new(r"\b(sk-[A-Za-z0-9_-]{16,}|ghp_[A-Za-z0-9]{20,}|AKIA[0-9A-Z]{16})\b").unwrap());

    let s1 = sms.replace_all(input, "${1}${2}[REDACTED_CODE]");
    let s2 = id_card.replace_all(&s1, "[REDACTED_ID]");
    let s3 = bank.replace_all(&s2, "[REDACTED_CARD]");
    let s4 = secret.replace_all(&s3, "[REDACTED_SECRET]");
    s4.into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_sms_codes_id_cards_bank_cards_and_api_keys() {
        let text = "您的验证码：482910，身份证 11010119900101123X，卡号 6222 0210 0112 3456 789，key sk-abcdef1234567890abcd";
        let out = redact_sensitive_text(text);
        assert!(out.contains("验证码：[REDACTED_CODE]"));
        assert!(out.contains("[REDACTED_ID]"));
        assert!(out.contains("[REDACTED_CARD]"));
        assert!(out.contains("[REDACTED_SECRET]"));
        assert!(!out.contains("482910"));
        assert!(!out.contains("11010119900101123X"));
        assert!(!out.contains("sk-abcdef"));
    }
}
