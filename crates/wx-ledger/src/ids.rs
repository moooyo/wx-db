//! Typed, scoped external identifiers and deterministic replay-safe ID derivation.
//!
//! Identifiers are always typed and qualified by provider and scope (e.g. merchant/issuer
//! or account) so that distinct authoritative payment IDs act as explicit negative matches
//! and merchant-scoped order IDs never collide across different merchants.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Semantic category of an external financial identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdKind {
    /// Authoritative payment or transaction ID issued by a payment provider (e.g. WeChat `交易单号`).
    PaymentId,
    /// Merchant-scoped order ID (e.g. WeChat `商户单号`). Not globally unique across merchants.
    MerchantOrderId,
    /// Authoritative P2P or bank transfer ID.
    TransferId,
    /// Authoritative refund transaction ID issued by a provider.
    RefundId,
    /// Reference from a refund to the original authoritative `PaymentId`.
    OriginalPaymentId,
    /// Reference from a refund to the original merchant-scoped `MerchantOrderId`.
    OriginalMerchantOrderId,
    /// Statement file and row coordinates (`<file_id>:<row_no>`). Identifies an observation
    /// within a file, never the economic transaction across overlapping statements.
    RowLocator,
}

impl IdKind {
    /// Return `true` when this identifier kind carries authoritative economic transaction identity.
    pub fn is_authoritative(self) -> bool {
        matches!(self, Self::PaymentId | Self::TransferId | Self::RefundId)
    }

    /// Stable string label used in domain-separated ID hashing.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PaymentId => "payment_id",
            Self::MerchantOrderId => "merchant_order_id",
            Self::TransferId => "transfer_id",
            Self::RefundId => "refund_id",
            Self::OriginalPaymentId => "original_payment_id",
            Self::OriginalMerchantOrderId => "original_merchant_order_id",
            Self::RowLocator => "row_locator",
        }
    }
}

/// Typed, provider- and scope-qualified external identifier.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ScopedId {
    /// Payment provider or source namespace (e.g. `"wechat_pay"`).
    pub provider: String,
    /// Namespace scope (e.g. `"provider"`, `"account:<id>"`, or `"merchant:<name>"`).
    pub scope: String,
    /// Identifier role.
    pub kind: IdKind,
    /// Raw trimmed identifier value.
    pub value: String,
}

impl ScopedId {
    /// Construct a generic [`ScopedId`].
    pub fn new(
        provider: impl Into<String>,
        scope: impl Into<String>,
        kind: IdKind,
        value: impl Into<String>,
    ) -> Self {
        Self {
            provider: provider.into().trim().to_string(),
            scope: scope.into().trim().to_string(),
            kind,
            value: value.into().trim().to_string(),
        }
    }

    /// Construct an authoritative provider-scoped `PaymentId`.
    pub fn payment_id(provider: impl Into<String>, value: impl Into<String>) -> Self {
        Self::new(provider, "provider", IdKind::PaymentId, value)
    }

    /// Construct a merchant-scoped `MerchantOrderId`.
    ///
    /// Scoping by merchant ensures identical merchant order numbers from different merchants
    /// never collapse into the same identifier.
    pub fn merchant_order_id(
        provider: impl Into<String>,
        merchant: &str,
        value: impl Into<String>,
    ) -> Self {
        Self::new(
            provider,
            merchant_scope(merchant),
            IdKind::MerchantOrderId,
            value,
        )
    }

    /// Construct an authoritative `TransferId`.
    pub fn transfer_id(provider: impl Into<String>, value: impl Into<String>) -> Self {
        Self::new(provider, "provider", IdKind::TransferId, value)
    }

    /// Construct an authoritative `RefundId`.
    pub fn refund_id(provider: impl Into<String>, value: impl Into<String>) -> Self {
        Self::new(provider, "provider", IdKind::RefundId, value)
    }

    /// Construct an explicit reference from a refund to an original `PaymentId`.
    pub fn original_payment_id(provider: impl Into<String>, value: impl Into<String>) -> Self {
        Self::new(provider, "provider", IdKind::OriginalPaymentId, value)
    }

    /// Construct an explicit reference from a refund to an original merchant-scoped order ID.
    pub fn original_merchant_order_id(
        provider: impl Into<String>,
        merchant: &str,
        value: impl Into<String>,
    ) -> Self {
        Self::new(
            provider,
            merchant_scope(merchant),
            IdKind::OriginalMerchantOrderId,
            value,
        )
    }

    /// Construct a statement row locator identifier (never used as economic identity).
    pub fn row_locator(file_id: &str, row_no: usize) -> Self {
        Self::new(
            "statement",
            file_id,
            IdKind::RowLocator,
            format!("{file_id}:{row_no}"),
        )
    }

    /// Return `true` when this identifier is authoritative for settlement identity.
    pub fn is_authoritative(&self) -> bool {
        self.kind.is_authoritative()
    }

    /// Canonical tuple key for deterministic hashing.
    pub(crate) fn canonical_key(&self) -> String {
        format!(
            "{}\x1f{}\x1f{}\x1f{}",
            self.provider,
            self.scope,
            self.kind.as_str(),
            self.value
        )
    }
}

/// Normalize a merchant/counterparty name into a canonical identifier scope string.
pub fn merchant_scope(merchant: &str) -> String {
    let trimmed = merchant.trim();
    if trimmed.is_empty() {
        "merchant:<unknown>".to_string()
    } else {
        format!("merchant:{trimmed}")
    }
}

/// Derive a deterministic, versioned, domain-separated identifier using SHA-256 with
/// unambiguous length-prefixed framing. Never uses random numbers or wall clocks.
pub fn deterministic_id(prefix: &str, domain: &str, parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    hasher.update((domain.len() as u64).to_be_bytes());
    hasher.update(domain.as_bytes());
    hasher.update((parts.len() as u64).to_be_bytes());
    for part in parts {
        hasher.update((part.len() as u64).to_be_bytes());
        hasher.update(part.as_bytes());
    }
    let digest = hasher.finalize();
    format!("{prefix}:{}", hex::encode(&digest[..12]))
}
