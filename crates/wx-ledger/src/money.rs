//! Checked integer money representation, ISO-4217 currency scales, and strict parsing.
//!
//! Money is always represented as exact integer minor units paired with an uppercase
//! ISO-4217 currency code and explicit decimal scale. Unsupported precision is rejected
//! rather than silently truncated.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Errors produced when constructing, parsing, or performing arithmetic on [`Money`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum MoneyError {
    /// Currency code is empty or unrecognized.
    UnknownCurrency { currency: String },
    /// Provided decimal scale does not match the currency's ISO-4217 scale.
    ScaleMismatch {
        currency: String,
        expected: u8,
        actual: u8,
    },
    /// Raw string contains more fractional digits than the currency's scale permits.
    /// The original value is retained verbatim rather than silently truncated.
    UnsupportedPrecision {
        currency: String,
        scale: u8,
        actual_decimals: usize,
        raw: String,
    },
    /// Raw string could not be parsed as a valid monetary value.
    MalformedAmount { raw: String, reason: String },
    /// Arithmetic was attempted between incompatible currencies or scales.
    CurrencyMismatch {
        left_currency: String,
        left_scale: u8,
        right_currency: String,
        right_scale: u8,
    },
    /// Checked integer arithmetic overflowed `i64`.
    Overflow { operation: String },
    /// A nonnegative monetary value was required but a negative amount was supplied.
    NegativeAmount { currency: String, minor: i64 },
}

impl fmt::Display for MoneyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownCurrency { currency } => write!(f, "unknown currency '{currency}'"),
            Self::ScaleMismatch {
                currency,
                expected,
                actual,
            } => write!(
                f,
                "scale mismatch for {currency}: expected {expected}, got {actual}"
            ),
            Self::UnsupportedPrecision {
                currency,
                scale,
                actual_decimals,
                raw,
            } => write!(
                f,
                "unsupported precision for {currency} (scale {scale}, got {actual_decimals} fractional digits) in '{raw}'"
            ),
            Self::MalformedAmount { raw, reason } => {
                write!(f, "malformed monetary amount '{raw}': {reason}")
            }
            Self::CurrencyMismatch {
                left_currency,
                left_scale,
                right_currency,
                right_scale,
            } => write!(
                f,
                "currency mismatch: {left_currency}(scale {left_scale}) vs {right_currency}(scale {right_scale})"
            ),
            Self::Overflow { operation } => write!(f, "checked integer overflow during {operation}"),
            Self::NegativeAmount { currency, minor } => {
                write!(f, "negative amount {minor} not permitted for {currency}")
            }
        }
    }
}

impl std::error::Error for MoneyError {}

/// Exact integer monetary value in minor units, bound to an ISO-4217 currency and scale.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Money {
    /// Uppercase ISO-4217 currency code (e.g. `"CNY"`, `"USD"`, `"JPY"`).
    pub currency: String,
    /// Number of decimal digits (minor units per major unit = `10^scale`).
    pub scale: u8,
    /// Exact integer value in minor units.
    pub minor: i64,
}

/// Return the ISO-4217 minor-unit decimal scale for supported currencies.
pub fn currency_scale(currency: &str) -> Option<u8> {
    match currency.trim().to_ascii_uppercase().as_str() {
        "JPY" | "KRW" | "VND" | "CLP" | "ISK" => Some(0),
        "CNY" | "USD" | "EUR" | "HKD" | "GBP" | "SGD" | "AUD" | "CAD" | "CHF" | "TWD" | "MOP"
        | "THB" | "MYR" | "NZD" | "SEK" | "NOK" | "DKK" | "INR" | "BRL" | "MXN" | "RUB" | "ZAR"
        | "PHP" | "IDR" => Some(2),
        "KWD" | "BHD" | "OMR" | "JOD" | "TND" => Some(3),
        _ => None,
    }
}

/// Format an integer minor-unit amount using an explicit decimal scale.
pub fn format_minor_amount(minor: i64, scale: u8) -> String {
    let sign = if minor < 0 { "-" } else { "" };
    let abs = minor.unsigned_abs();
    if scale == 0 {
        format!("{sign}{abs}")
    } else {
        let factor = 10_u64.pow(scale as u32);
        let whole = abs / factor;
        let frac = abs % factor;
        format!("{sign}{whole}.{frac:0width$}", width = scale as usize)
    }
}

/// Strictly parse a monetary string (defaulting bare numeric strings to `"CNY"`).
pub fn parse_money(raw: &str) -> Result<Money, MoneyError> {
    Money::parse(raw)
}

impl Money {
    /// Construct a [`Money`] value using the currency's canonical ISO-4217 scale.
    pub fn new(currency: &str, minor: i64) -> Result<Self, MoneyError> {
        let code = currency.trim().to_ascii_uppercase();
        let scale = currency_scale(&code).ok_or_else(|| MoneyError::UnknownCurrency {
            currency: code.clone(),
        })?;
        Ok(Self {
            currency: code,
            scale,
            minor,
        })
    }

    /// Construct a [`Money`] value with an explicit scale, validating it against ISO-4217.
    pub fn with_scale(currency: &str, scale: u8, minor: i64) -> Result<Self, MoneyError> {
        let code = currency.trim().to_ascii_uppercase();
        let expected = currency_scale(&code).ok_or_else(|| MoneyError::UnknownCurrency {
            currency: code.clone(),
        })?;
        if scale != expected {
            return Err(MoneyError::ScaleMismatch {
                currency: code,
                expected,
                actual: scale,
            });
        }
        Ok(Self {
            currency: code,
            scale,
            minor,
        })
    }

    /// Validate that this value's currency and scale are mutually consistent.
    pub fn validate(&self) -> Result<(), MoneyError> {
        let expected =
            currency_scale(&self.currency).ok_or_else(|| MoneyError::UnknownCurrency {
                currency: self.currency.clone(),
            })?;
        if self.scale != expected {
            return Err(MoneyError::ScaleMismatch {
                currency: self.currency.clone(),
                expected,
                actual: self.scale,
            });
        }
        Ok(())
    }

    /// Strictly parse a monetary string such as `"¥33.00"`, `"USD 10.00"`, `"JPY 1,000"`,
    /// `"$12.50"`, `"€9.99"`, or `"120.00"` (defaulting bare numeric strings to `"CNY"`).
    ///
    /// Rejects unsupported fractional precision (e.g. `"¥12.345"` or `"JPY 1000.5"`)
    /// rather than truncating.
    pub fn parse(raw: &str) -> Result<Self, MoneyError> {
        Self::parse_with_default_currency(raw, "CNY")
    }

    /// Strictly parse a monetary string with a caller-specified default currency when no
    /// currency code or symbol is embedded in `raw`.
    pub fn parse_with_default_currency(
        raw: &str,
        default_currency: &str,
    ) -> Result<Self, MoneyError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(MoneyError::MalformedAmount {
                raw: raw.to_string(),
                reason: "empty amount string".to_string(),
            });
        }

        let (currency, remainder) = detect_currency_and_strip(trimmed, default_currency)?;
        let scale = currency_scale(&currency).ok_or_else(|| MoneyError::UnknownCurrency {
            currency: currency.clone(),
        })?;

        let minor = parse_strict_decimal_minor(remainder.trim(), &currency, scale, raw)?;
        Ok(Self {
            currency,
            scale,
            minor,
        })
    }

    /// Parse a monetary string and additionally require `minor >= 0`.
    pub fn parse_nonnegative(raw: &str, default_currency: &str) -> Result<Self, MoneyError> {
        let money = Self::parse_with_default_currency(raw, default_currency)?;
        if money.minor < 0 {
            return Err(MoneyError::NegativeAmount {
                currency: money.currency,
                minor: money.minor,
            });
        }
        Ok(money)
    }

    /// Return `true` if `self` and `other` have identical currency and scale.
    pub fn is_compatible(&self, other: &Self) -> bool {
        self.currency == other.currency && self.scale == other.scale
    }

    /// Checked addition requiring matching currency and scale.
    pub fn checked_add(&self, other: &Self) -> Result<Self, MoneyError> {
        if !self.is_compatible(other) {
            return Err(MoneyError::CurrencyMismatch {
                left_currency: self.currency.clone(),
                left_scale: self.scale,
                right_currency: other.currency.clone(),
                right_scale: other.scale,
            });
        }
        let minor = self
            .minor
            .checked_add(other.minor)
            .ok_or_else(|| MoneyError::Overflow {
                operation: format!("add {} + {} {}", self.minor, other.minor, self.currency),
            })?;
        Ok(Self {
            currency: self.currency.clone(),
            scale: self.scale,
            minor,
        })
    }

    /// Checked subtraction requiring matching currency and scale.
    pub fn checked_sub(&self, other: &Self) -> Result<Self, MoneyError> {
        if !self.is_compatible(other) {
            return Err(MoneyError::CurrencyMismatch {
                left_currency: self.currency.clone(),
                left_scale: self.scale,
                right_currency: other.currency.clone(),
                right_scale: other.scale,
            });
        }
        let minor = self
            .minor
            .checked_sub(other.minor)
            .ok_or_else(|| MoneyError::Overflow {
                operation: format!("sub {} - {} {}", self.minor, other.minor, self.currency),
            })?;
        Ok(Self {
            currency: self.currency.clone(),
            scale: self.scale,
            minor,
        })
    }

    /// Checked negation.
    pub fn checked_neg(&self) -> Result<Self, MoneyError> {
        let minor = self
            .minor
            .checked_neg()
            .ok_or_else(|| MoneyError::Overflow {
                operation: format!("neg {} {}", self.minor, self.currency),
            })?;
        Ok(Self {
            currency: self.currency.clone(),
            scale: self.scale,
            minor,
        })
    }

    /// Format as `"<amount> <CURRENCY>"`, e.g. `"33.00 CNY"` or `"1000 JPY"`.
    pub fn display_amount(&self) -> String {
        format!(
            "{} {}",
            format_minor_amount(self.minor, self.scale),
            self.currency
        )
    }
}

impl fmt::Display for Money {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display_amount())
    }
}

fn detect_currency_and_strip(
    input: &str,
    default_currency: &str,
) -> Result<(String, String), MoneyError> {
    // Handle optional leading sign before symbol, e.g. "-¥33.00" or "+$10.00".
    let (leading_sign, rest) = if let Some(s) = input.strip_prefix('-') {
        ("-", s.trim_start())
    } else if let Some(s) = input.strip_prefix('+') {
        ("", s.trim_start())
    } else {
        ("", input)
    };

    // Strip optional trailing "元" used in WeChat preamble totals.
    let rest = rest.strip_suffix('元').unwrap_or(rest).trim();

    // Check explicit 3-letter ISO currency prefixes or suffixes first.
    let known_codes = [
        "CNY", "USD", "JPY", "EUR", "HKD", "GBP", "KRW", "SGD", "AUD", "CAD", "CHF", "TWD", "MOP",
        "THB", "MYR", "NZD", "SEK", "NOK", "DKK", "INR", "BRL", "MXN", "RUB", "ZAR", "PHP", "IDR",
        "VND", "CLP", "ISK", "KWD", "BHD", "OMR", "JOD", "TND",
    ];
    let upper = rest.to_ascii_uppercase();
    for code in known_codes {
        if let Some(after) = upper.strip_prefix(code) {
            if after.is_empty()
                || after.starts_with(|c: char| {
                    c.is_whitespace()
                        || c.is_ascii_digit()
                        || matches!(c, '-' | '+' | '¥' | '￥' | '$' | '€' | '£' | '₩')
                })
            {
                let tail = &rest[code.len()..];
                let tail = tail.trim_start();
                let tail = tail
                    .strip_prefix('¥')
                    .or_else(|| tail.strip_prefix('￥'))
                    .or_else(|| tail.strip_prefix('$'))
                    .or_else(|| tail.strip_prefix('€'))
                    .or_else(|| tail.strip_prefix('£'))
                    .or_else(|| tail.strip_prefix('₩'))
                    .unwrap_or(tail)
                    .trim();
                return Ok((code.to_string(), format!("{leading_sign}{tail}")));
            }
        }
        if let Some(before) = upper.strip_suffix(code) {
            let trimmed_before = before.trim_end();
            if !trimmed_before.is_empty()
                && trimmed_before
                    .chars()
                    .last()
                    .is_some_and(|c| c.is_ascii_digit())
            {
                let head = rest[..rest.len() - code.len()].trim();
                return Ok((code.to_string(), format!("{leading_sign}{head}")));
            }
        }
    }

    // Check multi-character and single-character currency symbols.
    let symbol_map: &[(&str, &str)] = &[
        ("JP¥", "JPY"),
        ("JP￥", "JPY"),
        ("US$", "USD"),
        ("HK$", "HKD"),
        ("NT$", "TWD"),
        ("S$", "SGD"),
        ("A$", "AUD"),
        ("C$", "CAD"),
        ("RMB", "CNY"),
        ("¥", "CNY"),
        ("￥", "CNY"),
        ("$", "USD"),
        ("€", "EUR"),
        ("£", "GBP"),
        ("₩", "KRW"),
    ];
    for &(sym, code) in symbol_map {
        if let Some(after) = rest.strip_prefix(sym) {
            return Ok((code.to_string(), format!("{leading_sign}{}", after.trim())));
        }
    }

    let fallback = default_currency.trim().to_ascii_uppercase();
    Ok((fallback, format!("{leading_sign}{rest}")))
}

fn parse_strict_decimal_minor(
    num: &str,
    currency: &str,
    scale: u8,
    raw: &str,
) -> Result<i64, MoneyError> {
    if num.is_empty() {
        return Err(MoneyError::MalformedAmount {
            raw: raw.to_string(),
            reason: "missing numeric digits".to_string(),
        });
    }

    let (negative, unsigned) = if let Some(s) = num.strip_prefix('-') {
        (true, s.trim_start())
    } else if let Some(s) = num.strip_prefix('+') {
        (false, s.trim_start())
    } else {
        (false, num)
    };

    if unsigned.is_empty() {
        return Err(MoneyError::MalformedAmount {
            raw: raw.to_string(),
            reason: "missing digits after sign".to_string(),
        });
    }

    let cleaned: String = unsigned.chars().filter(|&c| c != ',').collect();
    // Reject misplaced commas (e.g. leading/trailing or consecutive commas) or invalid characters.
    if unsigned.starts_with(',') || unsigned.ends_with(',') || unsigned.contains(",,") {
        return Err(MoneyError::MalformedAmount {
            raw: raw.to_string(),
            reason: "malformed thousands separator".to_string(),
        });
    }

    let mut parts = cleaned.split('.');
    let whole_s = parts.next().unwrap_or("");
    let frac_s = parts.next();
    if parts.next().is_some() {
        return Err(MoneyError::MalformedAmount {
            raw: raw.to_string(),
            reason: "multiple decimal points".to_string(),
        });
    }

    if whole_s.is_empty() || !whole_s.chars().all(|c| c.is_ascii_digit()) {
        return Err(MoneyError::MalformedAmount {
            raw: raw.to_string(),
            reason: "invalid integer part".to_string(),
        });
    }

    let frac_digits = match frac_s {
        Some(f) => {
            if f.is_empty() || !f.chars().all(|c| c.is_ascii_digit()) {
                return Err(MoneyError::MalformedAmount {
                    raw: raw.to_string(),
                    reason: "invalid fractional part".to_string(),
                });
            }
            f
        }
        None => "",
    };

    if frac_digits.len() > scale as usize {
        return Err(MoneyError::UnsupportedPrecision {
            currency: currency.to_string(),
            scale,
            actual_decimals: frac_digits.len(),
            raw: raw.to_string(),
        });
    }

    let whole: i64 = whole_s.parse().map_err(|_| MoneyError::Overflow {
        operation: format!("parse integer part '{whole_s}' of '{raw}'"),
    })?;

    let factor = 10_i64
        .checked_pow(scale as u32)
        .ok_or_else(|| MoneyError::Overflow {
            operation: format!("10^{scale}"),
        })?;

    let frac_minor: i64 = if scale == 0 {
        0
    } else {
        let mut padded = String::with_capacity(scale as usize);
        padded.push_str(frac_digits);
        while padded.len() < scale as usize {
            padded.push('0');
        }
        padded.parse().map_err(|_| MoneyError::Overflow {
            operation: format!("parse fractional part '{padded}' of '{raw}'"),
        })?
    };

    let abs_minor = whole
        .checked_mul(factor)
        .and_then(|v| v.checked_add(frac_minor))
        .ok_or_else(|| MoneyError::Overflow {
            operation: format!("scale amount '{raw}' to minor units"),
        })?;

    if negative {
        abs_minor.checked_neg().ok_or_else(|| MoneyError::Overflow {
            operation: format!("negate '{raw}'"),
        })
    } else {
        Ok(abs_minor)
    }
}
