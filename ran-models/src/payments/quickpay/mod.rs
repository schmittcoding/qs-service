use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::RechargeInfo;

/// `WebTransaction.TransactionType` value for QuickPay hosted checkout payments.
pub const QUICKPAY_PAYMENT_TYPE: i16 = 5;

/// Response returned to the web client after a QuickPay checkout is created.
#[derive(Serialize, Deserialize, Debug, Clone, utoipa::ToSchema)]
pub struct QuickPayCheckoutResponse {
    pub message: String,
    pub checkout_session_id: String,
    pub status: String,
    pub approval_url: String,
    pub recharge_info: RechargeInfo,
    pub transaction_id: Uuid,
    /// ISO-8601 timestamp, passed through as returned by QuickPay.
    pub expires_at: Option<String>,
}

/// Metadata attached to a QuickPay checkout. Both values are sent as strings.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct QuickPayMetadata {
    pub transaction_id: String,
    pub recharge_id: String,
}

/// Body of `POST /checkouts` sent to QuickPay.
#[derive(Serialize, Debug, Clone)]
pub struct QuickPayCreateCheckoutRequest {
    /// Amount in centavos.
    pub amount: i64,
    pub currency: String,
    pub reference: String,
    pub metadata: QuickPayMetadata,
    pub expires_in_minutes: u32,
    pub success_url: String,
    pub cancel_url: String,
}

/// Checkout object returned by QuickPay. Unknown fields (including payer data) are ignored.
#[derive(Deserialize, Debug, Clone)]
pub struct QuickPayCheckout {
    pub id: String,
    pub status: String,
    pub amount: i64,
    pub currency: String,
    pub livemode: bool,
    #[serde(default)]
    pub reference: Option<String>,
    #[serde(default)]
    pub metadata: Option<QuickPayMetadata>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub expires_at: Option<String>,
}

/// Webhook event envelope. `data` is kept untyped so payer objects are never deserialized.
#[derive(Deserialize, Debug)]
pub struct QuickPayWebhookEnvelope {
    pub id: String,
    #[serde(rename = "type")]
    pub r#type: String,
    pub livemode: Option<bool>,
    #[serde(default)]
    pub test: Option<bool>,
    #[serde(default)]
    pub data: serde_json::Value,
}

/// Acknowledgement body returned to QuickPay for webhook deliveries.
#[derive(Serialize, Deserialize, Debug, utoipa::ToSchema)]
pub struct QuickPayWebhookAck {
    pub received: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duplicate: Option<bool>,
}

/// QuickPay transaction row as returned by the `sp_QuickPay*` procedures.
#[derive(Debug, Clone)]
pub struct QuickPayTransactionRow {
    pub transaction_id: Uuid,
    pub user_num: i64,
    pub user_name: String,
    pub transaction_type: i16,
    pub transaction_price: f64,
    pub transaction_amount: f64,
    pub transaction_status: i16,
    pub provider_checkout_id: Option<String>,
    pub provider_live_mode: Option<bool>,
}

/// Result of `sp_QuickPayCompleteTransaction`.
#[derive(Debug, Clone, Copy)]
pub struct QuickPayCompleteResult {
    pub user_num: Option<i64>,
    pub affected_rows: i32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_webhook_ack_omits_duplicate_when_none() {
        let ack = QuickPayWebhookAck {
            received: true,
            duplicate: None,
        };

        let json = serde_json::to_string(&ack).expect("should serialize");
        assert_eq!(json, r#"{"received":true}"#);
    }

    #[test]
    fn test_webhook_ack_includes_duplicate_when_set() {
        let ack = QuickPayWebhookAck {
            received: true,
            duplicate: Some(true),
        };

        let json = serde_json::to_string(&ack).expect("should serialize");
        assert_eq!(json, r#"{"received":true,"duplicate":true}"#);
    }

    #[test]
    fn test_checkout_ignores_extra_fields() {
        let body = r#"{
            "id": "cs_abc123",
            "object": "checkout",
            "status": "paid",
            "amount": 10000,
            "currency": "PHP",
            "livemode": false,
            "reference": "qs-00000000-0000-0000-0000-000000000000",
            "metadata": {
                "transaction_id": "00000000-0000-0000-0000-000000000000",
                "recharge_id": "11111111-1111-1111-1111-111111111111"
            },
            "url": "https://quickpayph.com/c/cs_abc123",
            "expires_at": "2026-12-07T10:30:00Z",
            "paid_at": "2026-12-07T10:05:00Z",
            "payer": {"name": "Test Payer", "email": "payer@example.invalid"}
        }"#;

        let checkout: QuickPayCheckout = serde_json::from_str(body).expect("should deserialize");
        assert_eq!(checkout.id, "cs_abc123");
        assert_eq!(checkout.status, "paid");
        assert_eq!(checkout.amount, 10000);
        assert!(!checkout.livemode);
        assert_eq!(
            checkout.metadata,
            Some(QuickPayMetadata {
                transaction_id: "00000000-0000-0000-0000-000000000000".to_string(),
                recharge_id: "11111111-1111-1111-1111-111111111111".to_string(),
            })
        );
        assert_eq!(checkout.expires_at.as_deref(), Some("2026-12-07T10:30:00Z"));
    }

    #[test]
    fn test_checkout_optional_fields_default_to_none() {
        let body = r#"{
            "id": "cs_abc123",
            "status": "open",
            "amount": 10000,
            "currency": "PHP",
            "livemode": false
        }"#;

        let checkout: QuickPayCheckout = serde_json::from_str(body).expect("should deserialize");
        assert!(checkout.reference.is_none());
        assert!(checkout.metadata.is_none());
        assert!(checkout.url.is_none());
        assert!(checkout.expires_at.is_none());
    }

    #[test]
    fn test_envelope_parses_integer_payment_id() {
        let body = r#"{
            "id": "evt_abc123",
            "type": "checkout.extra_payment",
            "livemode": false,
            "data": {
                "checkout": {"id": "cs_abc123", "payer": {"name": "Test Payer"}},
                "payment": {"id": 42, "amount": 10000}
            }
        }"#;

        let envelope: QuickPayWebhookEnvelope =
            serde_json::from_str(body).expect("should deserialize");
        assert_eq!(envelope.id, "evt_abc123");
        assert_eq!(envelope.r#type, "checkout.extra_payment");
        assert_eq!(envelope.livemode, Some(false));
        assert!(envelope.test.is_none());
        assert_eq!(envelope.data["payment"]["id"].as_i64(), Some(42));
        assert_eq!(envelope.data["checkout"]["id"].as_str(), Some("cs_abc123"));
    }

    #[test]
    fn test_envelope_without_livemode_or_data_parses() {
        let body = r#"{"id": "evt_abc123", "type": "withdrawal.created"}"#;

        let envelope: QuickPayWebhookEnvelope =
            serde_json::from_str(body).expect("should deserialize");
        assert!(envelope.livemode.is_none());
        assert!(envelope.data.is_null());
    }
}
