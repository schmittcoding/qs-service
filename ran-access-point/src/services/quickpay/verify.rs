//! Pure QuickPay verification: webhook signatures, event envelopes, checkout validation,
//! create-response classification and the settle decision table.

use hmac::{Hmac, Mac};
use ran_models::payments::quickpay::{
    QuickPayCheckout, QuickPayCreateCheckoutRequest, QuickPayTransactionRow,
    QuickPayWebhookEnvelope,
};
use reqwest::header::HeaderMap;
use secrecy::{ExposeSecret, SecretString};
use sha2::Sha256;
use url::Url;
use uuid::Uuid;

use super::{QuickPayMode, ERROR_BODY_LIMIT};

const PROVIDER_ID_SUFFIX_LIMIT: usize = 64;
const SIGNATURE_HEADER_LIMIT: usize = 1024;
const SIGNATURE_TOLERANCE_SECONDS: u64 = 300;
const TIMESTAMP_DIGITS_LIMIT: usize = 12;
const CHECKOUT_HOST: &str = "quickpayph.com";
const CHECKOUT_URL_LIMIT: usize = 2048;
const MIN_PRICE_CENTAVOS: f64 = 10_000.0;
const MAX_PRICE_CENTAVOS: f64 = 5_000_000.0;

/// Upstream error codes are mapped onto this allowlist; upstream text is never kept.
pub const ERROR_CODES: [&str; 16] = [
    "invalid_input",
    "amount_too_small",
    "amount_too_large",
    "currency_not_available",
    "idempotency_mismatch",
    "idempotency_key_required",
    "in_progress",
    "too_many_attempts",
    "rate_limited",
    "gateway_unavailable",
    "invalid_api_key",
    "email_unverified",
    "insufficient_scope",
    "ip_not_allowed",
    "account_not_active",
    "not_found",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SigError {
    Missing,
    Multiple,
    TooLong,
    Malformed,
    Stale,
    Mismatch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventError {
    Json,
    EventId,
    LiveMode,
    Data,
    CheckoutId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventKind {
    Ignore,
    CheckoutPaid,
    CheckoutExpired,
    CheckoutExtraPayment,
}

/// A verified webhook event. Payer data is never read into it.
#[derive(Debug, Clone)]
pub struct ParsedEvent {
    pub event_id: String,
    pub event_type: String,
    pub kind: EventKind,
    pub checkout_id: Option<String>,
    pub metadata_transaction_id: Option<Uuid>,
    pub payment_id: Option<i64>,
}

/// The first field of a provider checkout that disagrees with what we expect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mismatch {
    Id,
    Status,
    LiveMode,
    Amount,
    Currency,
    Reference,
    Metadata,
    Url,
}

impl Mismatch {
    pub fn as_str(self) -> &'static str {
        match self {
            Mismatch::Id => "id",
            Mismatch::Status => "status",
            Mismatch::LiveMode => "livemode",
            Mismatch::Amount => "amount",
            Mismatch::Currency => "currency",
            Mismatch::Reference => "reference",
            Mismatch::Metadata => "metadata",
            Mismatch::Url => "url",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PriceError;

/// A checkout that passed `validate_created`; `url` is already pinned to the QuickPay host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedCheckout {
    pub id: String,
    pub url: String,
    pub expires_at: Option<String>,
    pub livemode: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreateOutcome {
    Created(CreatedCheckout),
    /// The checkout may or may not exist; the transaction stays pending.
    Ambiguous,
    Rejected {
        status: u16,
        code: Option<&'static str>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettleAction {
    Complete,
    AlreadyCredited,
    Mismatch(Mismatch),
    Expire,
    LeaveOpen,
    Nothing,
}

/// `^{prefix}[A-Za-z0-9]{1,64}$`
pub fn valid_provider_id(v: &str, prefix: &str) -> bool {
    v.strip_prefix(prefix).is_some_and(|suffix| {
        !suffix.is_empty()
            && suffix.len() <= PROVIDER_ID_SUFFIX_LIMIT
            && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
    })
}

/// Maps `{"error":"<code>"}` or `{"error":{"code":"<code>"}}` onto `ERROR_CODES`.
pub fn error_code(body: &[u8]) -> Option<&'static str> {
    if body.len() > ERROR_BODY_LIMIT {
        return None;
    }
    let body: serde_json::Value = serde_json::from_slice(body).ok()?;
    let error = &body["error"];
    let code = error.as_str().or_else(|| error["code"].as_str())?;
    ERROR_CODES.iter().copied().find(|known| *known == code)
}

/// Verifies `QuickPay-Signature: t=<unix>,v1=<hex>` over `t + "." + body` in constant time.
pub fn verify_signature(
    header_values: &[&[u8]],
    body: &[u8],
    secret: &SecretString,
    now_unix: i64,
) -> Result<(), SigError> {
    let header = match header_values {
        [] => return Err(SigError::Missing),
        [header] => *header,
        _ => return Err(SigError::Multiple),
    };
    if header.len() > SIGNATURE_HEADER_LIMIT {
        return Err(SigError::TooLong);
    }
    let header = std::str::from_utf8(header).map_err(|_| SigError::Malformed)?;

    let mut timestamp = None;
    let mut signature = None;
    for field in header.split(',') {
        let (name, value) = field.split_once('=').ok_or(SigError::Malformed)?;
        let slot = match name {
            "t" => &mut timestamp,
            "v1" => &mut signature,
            _ => return Err(SigError::Malformed),
        };
        if slot.replace(value).is_some() {
            return Err(SigError::Malformed);
        }
    }
    let (Some(timestamp), Some(signature)) = (timestamp, signature) else {
        return Err(SigError::Malformed);
    };

    if timestamp.is_empty()
        || timestamp.len() > TIMESTAMP_DIGITS_LIMIT
        || !timestamp.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(SigError::Malformed);
    }
    let sent_at: i64 = timestamp.parse().map_err(|_| SigError::Malformed)?;

    if signature.len() != 64
        || !signature
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(SigError::Malformed);
    }
    let mut expected = [0u8; 32];
    hex::decode_to_slice(signature, &mut expected).map_err(|_| SigError::Malformed)?;

    if now_unix.abs_diff(sent_at) > SIGNATURE_TOLERANCE_SECONDS {
        return Err(SigError::Stale);
    }

    let mut mac = Hmac::<Sha256>::new_from_slice(secret.expose_secret().as_bytes())
        .map_err(|_| SigError::Mismatch)?;
    mac.update(timestamp.as_bytes());
    mac.update(b".");
    mac.update(body);
    mac.verify_slice(&expected).map_err(|_| SigError::Mismatch)
}

/// Parses a signature-verified event body. Ignorable events are returned before the
/// livemode check, because `payout_account.*` events are always live.
pub fn parse_envelope(body: &[u8], mode: QuickPayMode) -> Result<ParsedEvent, EventError> {
    let envelope: QuickPayWebhookEnvelope =
        serde_json::from_slice(body).map_err(|_| EventError::Json)?;
    if !valid_provider_id(&envelope.id, "evt_") {
        return Err(EventError::EventId);
    }

    let kind = match envelope.r#type.as_str() {
        "checkout.paid" => EventKind::CheckoutPaid,
        "checkout.expired" => EventKind::CheckoutExpired,
        "checkout.extra_payment" => EventKind::CheckoutExtraPayment,
        _ => EventKind::Ignore,
    };

    if envelope.test == Some(true) || kind == EventKind::Ignore {
        return Ok(ParsedEvent {
            event_id: envelope.id,
            event_type: envelope.r#type,
            kind: EventKind::Ignore,
            checkout_id: None,
            metadata_transaction_id: None,
            payment_id: None,
        });
    }

    if envelope.livemode != Some(mode.is_live()) {
        return Err(EventError::LiveMode);
    }
    if !envelope.data.is_object() {
        return Err(EventError::Data);
    }

    let (checkout, payment_id) = if kind == EventKind::CheckoutExtraPayment {
        let payment = &envelope.data["payment"];
        if !payment.is_object() {
            return Err(EventError::Data);
        }
        (&envelope.data["checkout"], payment["id"].as_i64())
    } else {
        (&envelope.data, None)
    };

    let checkout_id = checkout["id"]
        .as_str()
        .filter(|id| valid_provider_id(id, "cs_"))
        .ok_or(EventError::CheckoutId)?
        .to_string();
    let metadata_transaction_id = checkout["metadata"]["transaction_id"]
        .as_str()
        .and_then(|value| Uuid::parse_str(value).ok());

    Ok(ParsedEvent {
        event_id: envelope.id,
        event_type: envelope.r#type,
        kind,
        checkout_id: Some(checkout_id),
        metadata_transaction_id,
        payment_id,
    })
}

/// Pins the hosted checkout URL to exactly `https://quickpayph.com/c/{id}`.
pub fn checkout_url_valid(url: &str, id: &str) -> bool {
    if url.len() > CHECKOUT_URL_LIMIT {
        return false;
    }
    let Ok(parsed) = Url::parse(url) else {
        return false;
    };

    parsed.scheme() == "https"
        && parsed.host_str() == Some(CHECKOUT_HOST)
        && parsed.port().is_none()
        && parsed.port_or_known_default() == Some(443)
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.query().is_none()
        && parsed.fragment().is_none()
        && parsed.path() == format!("/c/{id}")
        // The parser drops an explicit default port and normalises case; refuse both.
        && parsed.as_str() == url
}

/// Checks that a newly created checkout echoes the request.
pub fn validate_created(
    resp: &QuickPayCheckout,
    req: &QuickPayCreateCheckoutRequest,
    mode: QuickPayMode,
) -> Result<(), Mismatch> {
    if !valid_provider_id(&resp.id, "cs_") {
        return Err(Mismatch::Id);
    }
    if resp.status != "open" {
        return Err(Mismatch::Status);
    }
    if resp.livemode != mode.is_live() {
        return Err(Mismatch::LiveMode);
    }
    if resp.amount != req.amount {
        return Err(Mismatch::Amount);
    }
    if resp.currency != req.currency {
        return Err(Mismatch::Currency);
    }
    if resp.metadata.as_ref() != Some(&req.metadata) {
        return Err(Mismatch::Metadata);
    }
    if resp.reference.as_deref() != Some(req.reference.as_str()) {
        return Err(Mismatch::Reference);
    }
    if !resp
        .url
        .as_deref()
        .is_some_and(|url| checkout_url_valid(url, &resp.id))
    {
        return Err(Mismatch::Url);
    }
    Ok(())
}

/// Checks that a retrieved checkout is paid and belongs to `row`. Must pass before crediting.
pub fn validate_paid(
    c: &QuickPayCheckout,
    row: &QuickPayTransactionRow,
    mode: QuickPayMode,
) -> Result<(), Mismatch> {
    if c.status != "paid" {
        return Err(Mismatch::Status);
    }
    let expected_amount = price_to_centavos(row.transaction_price).map_err(|_| Mismatch::Amount)?;
    if c.amount != expected_amount {
        return Err(Mismatch::Amount);
    }
    if c.currency != "PHP" {
        return Err(Mismatch::Currency);
    }
    if c.livemode != mode.is_live() || row.provider_live_mode != Some(c.livemode) {
        return Err(Mismatch::LiveMode);
    }

    let transaction_id = row.transaction_id.to_string();
    if c.metadata.as_ref().map(|m| m.transaction_id.as_str()) != Some(transaction_id.as_str()) {
        return Err(Mismatch::Metadata);
    }
    if c.reference.as_deref() != Some(transaction_id.as_str()) {
        return Err(Mismatch::Reference);
    }
    if Some(&c.id) != row.provider_checkout_id.as_ref() {
        return Err(Mismatch::Id);
    }
    Ok(())
}

/// Converts a whole-peso PHP price from 100 to 50000 into centavos.
pub fn price_to_centavos(amount: f64) -> Result<i64, PriceError> {
    if !amount.is_finite() {
        return Err(PriceError);
    }
    let centavos = (amount * 100.0).round();
    if !(MIN_PRICE_CENTAVOS..=MAX_PRICE_CENTAVOS).contains(&centavos) {
        return Err(PriceError);
    }
    let centavos = centavos as i64;
    if centavos % 100 != 0 {
        return Err(PriceError);
    }
    Ok(centavos)
}

/// Classifies a `POST /checkouts` result. `status` is `None` on transport error or timeout.
pub fn classify(
    status: Option<u16>,
    headers: &HeaderMap,
    body: Option<&[u8]>,
    req: &QuickPayCreateCheckoutRequest,
    mode: QuickPayMode,
) -> CreateOutcome {
    let Some(status) = status else {
        return CreateOutcome::Ambiguous;
    };

    if status == 201 || (status == 200 && idempotent_replayed(headers)) {
        return body
            .and_then(|body| serde_json::from_slice::<QuickPayCheckout>(body).ok())
            .filter(|checkout| validate_created(checkout, req, mode).is_ok())
            .and_then(|checkout| {
                Some(CreateOutcome::Created(CreatedCheckout {
                    url: checkout.url?,
                    id: checkout.id,
                    expires_at: checkout.expires_at,
                    livemode: checkout.livemode,
                }))
            })
            .unwrap_or(CreateOutcome::Ambiguous);
    }

    match status {
        409 if body.and_then(error_code) == Some("in_progress") => CreateOutcome::Ambiguous,
        429 => CreateOutcome::Ambiguous,
        400..=499 => CreateOutcome::Rejected {
            status,
            code: body.and_then(error_code),
        },
        _ => CreateOutcome::Ambiguous,
    }
}

/// Exactly one `Idempotent-Replayed: true` header.
fn idempotent_replayed(headers: &HeaderMap) -> bool {
    let mut values = headers.get_all("idempotent-replayed").iter();
    matches!(
        (values.next(), values.next()),
        (Some(value), None) if value.as_bytes() == b"true"
    )
}

/// Decides what to do with a transaction given the provider checkout status.
/// `paid_check` is the result of `validate_paid` and only matters when the checkout is paid.
pub fn settle_action(
    row_status: i16,
    checkout_status: &str,
    paid_check: Result<(), Mismatch>,
) -> SettleAction {
    match checkout_status {
        "paid" => match paid_check {
            Err(mismatch) => SettleAction::Mismatch(mismatch),
            Ok(()) if row_status == 1 => SettleAction::AlreadyCredited,
            Ok(()) if row_status == 0 || row_status == 2 => SettleAction::Complete,
            Ok(()) => SettleAction::Nothing,
        },
        "expired" if row_status == 0 => SettleAction::Expire,
        "open" => SettleAction::LeaveOpen,
        _ => SettleAction::Nothing,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ran_models::payments::quickpay::QuickPayMetadata;
    use reqwest::header::HeaderValue;

    const NOW: i64 = 1_765_000_000;
    const CHECKOUT_ID: &str = "cs_abc123";
    const PAID_BODY: &[u8] =
        br#"{"id":"evt_abc123","type":"checkout.paid","livemode":false,"data":{"id":"cs_abc123"}}"#;

    fn fake_webhook_secret() -> SecretString {
        SecretString::from("whsec_".to_string() + &"x".repeat(32))
    }

    fn sign_with(key: &[u8], timestamp: &str, body: &[u8]) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("hmac accepts any key length");
        mac.update(timestamp.as_bytes());
        mac.update(b".");
        mac.update(body);
        hex::encode(mac.finalize().into_bytes())
    }

    fn signature_header(timestamp: i64, body: &[u8]) -> String {
        let secret = fake_webhook_secret();
        let t = timestamp.to_string();
        let v1 = sign_with(secret.expose_secret().as_bytes(), &t, body);
        format!("t={t},v1={v1}")
    }

    fn verify(header: &str, body: &[u8]) -> Result<(), SigError> {
        verify_signature(&[header.as_bytes()], body, &fake_webhook_secret(), NOW)
    }

    fn tx_id() -> Uuid {
        Uuid::parse_str("00000000-0000-0000-0000-0000000000aa").expect("valid uuid")
    }

    fn recharge_id() -> Uuid {
        Uuid::parse_str("11111111-1111-1111-1111-111111111111").expect("valid uuid")
    }

    fn checkout_url() -> String {
        format!("https://quickpayph.com/c/{CHECKOUT_ID}")
    }

    fn create_request() -> QuickPayCreateCheckoutRequest {
        QuickPayCreateCheckoutRequest {
            amount: 10_000,
            currency: "PHP".to_string(),
            reference: tx_id().to_string(),
            metadata: QuickPayMetadata {
                transaction_id: tx_id().to_string(),
                recharge_id: recharge_id().to_string(),
            },
            expires_in_minutes: 30,
            success_url: "https://example.invalid/success".to_string(),
            cancel_url: "https://example.invalid/cancel".to_string(),
        }
    }

    fn open_checkout() -> QuickPayCheckout {
        QuickPayCheckout {
            id: CHECKOUT_ID.to_string(),
            status: "open".to_string(),
            amount: 10_000,
            currency: "PHP".to_string(),
            livemode: false,
            reference: Some(tx_id().to_string()),
            metadata: Some(QuickPayMetadata {
                transaction_id: tx_id().to_string(),
                recharge_id: recharge_id().to_string(),
            }),
            url: Some(checkout_url()),
            expires_at: Some("2026-12-07T10:30:00Z".to_string()),
        }
    }

    fn paid_checkout() -> QuickPayCheckout {
        QuickPayCheckout {
            status: "paid".to_string(),
            ..open_checkout()
        }
    }

    fn pending_row() -> QuickPayTransactionRow {
        QuickPayTransactionRow {
            transaction_id: tx_id(),
            user_num: 12,
            user_name: "tester".to_string(),
            transaction_type: 5,
            transaction_price: 100.0,
            transaction_amount: 1000.0,
            transaction_status: 0,
            provider_checkout_id: Some(CHECKOUT_ID.to_string()),
            provider_live_mode: Some(false),
        }
    }

    fn checkout_json(checkout: &QuickPayCheckout) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "id": checkout.id,
            "object": "checkout",
            "status": checkout.status,
            "amount": checkout.amount,
            "currency": checkout.currency,
            "livemode": checkout.livemode,
            "reference": checkout.reference,
            "metadata": checkout.metadata,
            "url": checkout.url,
            "expires_at": checkout.expires_at,
        }))
        .expect("should serialize")
    }

    fn classify_with(
        status: Option<u16>,
        headers: &HeaderMap,
        body: Option<&[u8]>,
    ) -> CreateOutcome {
        classify(status, headers, body, &create_request(), QuickPayMode::Test)
    }

    fn replay_headers(values: &[&'static str]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append("Idempotent-Replayed", HeaderValue::from_static(value));
        }
        headers
    }

    // Signature

    #[test]
    fn test_signature_valid_passes() {
        assert_eq!(verify(&signature_header(NOW, PAID_BODY), PAID_BODY), Ok(()));
    }

    #[test]
    fn test_signature_tolerance_boundaries() {
        for offset in [-300, 300] {
            let header = signature_header(NOW + offset, PAID_BODY);
            assert_eq!(verify(&header, PAID_BODY), Ok(()), "{offset}");
        }
        for offset in [-301, 301] {
            let header = signature_header(NOW + offset, PAID_BODY);
            assert_eq!(verify(&header, PAID_BODY), Err(SigError::Stale), "{offset}");
        }
    }

    #[test]
    fn test_signature_tampered_body_fails() {
        let header = signature_header(NOW, PAID_BODY);
        let tampered = br#"{"id":"evt_abc123","type":"checkout.paid","livemode":false,"data":{"id":"cs_abc124"}}"#;
        assert_eq!(verify(&header, tampered), Err(SigError::Mismatch));
    }

    #[test]
    fn test_signature_tampered_v1_fails() {
        let header = signature_header(NOW, PAID_BODY);
        let last = header.chars().last().expect("non-empty");
        let replacement = if last == '0' { '1' } else { '0' };
        let tampered = format!("{}{replacement}", &header[..header.len() - 1]);
        assert_eq!(verify(&tampered, PAID_BODY), Err(SigError::Mismatch));
    }

    #[test]
    fn test_signature_duplicate_or_unknown_fields_are_malformed() {
        let header = signature_header(NOW, PAID_BODY);
        let v1 = header.split_once(",v1=").expect("has v1").1;
        let cases = [
            format!("t={NOW},t={NOW},v1={v1}"),
            format!("t={NOW},v1={v1},v1={v1}"),
            format!("t={NOW},v1={v1},v0={v1}"),
            format!("t={NOW}"),
            format!("v1={v1}"),
            format!("t={NOW};v1={v1}"),
            format!("t=,v1={v1}"),
            format!("t=-{NOW},v1={v1}"),
            format!("t=1234567890123,v1={v1}"),
        ];
        for case in cases {
            assert_eq!(verify(&case, PAID_BODY), Err(SigError::Malformed), "{case}");
        }
    }

    #[test]
    fn test_signature_header_count_and_length() {
        let secret = fake_webhook_secret();
        let header = signature_header(NOW, PAID_BODY);

        assert_eq!(
            verify_signature(&[], PAID_BODY, &secret, NOW),
            Err(SigError::Missing)
        );
        assert_eq!(
            verify_signature(
                &[header.as_bytes(), header.as_bytes()],
                PAID_BODY,
                &secret,
                NOW
            ),
            Err(SigError::Multiple)
        );

        let long = format!("{header},{}", "x".repeat(SIGNATURE_HEADER_LIMIT));
        assert_eq!(verify(&long, PAID_BODY), Err(SigError::TooLong));
    }

    #[test]
    fn test_signature_rejects_non_utf8_header() {
        let secret = fake_webhook_secret();
        let header: &[u8] = &[b't', b'=', 0xff];
        assert_eq!(
            verify_signature(&[header], PAID_BODY, &secret, NOW),
            Err(SigError::Malformed)
        );
    }

    #[test]
    fn test_signature_rejects_bad_v1_format() {
        let header = signature_header(NOW, PAID_BODY);
        let v1 = header.split_once(",v1=").expect("has v1").1;
        let cases = [
            format!("t={NOW},v1={}", v1.to_uppercase()),
            format!("t={NOW},v1={}g", &v1[..63]),
            format!("t={NOW},v1={}", &v1[..62]),
            format!("t={NOW},v1="),
        ];
        for case in cases {
            assert_eq!(verify(&case, PAID_BODY), Err(SigError::Malformed), "{case}");
        }
    }

    #[test]
    fn test_signature_keyed_without_whsec_prefix_fails() {
        let secret = fake_webhook_secret();
        let stripped = secret
            .expose_secret()
            .strip_prefix("whsec_")
            .expect("has prefix");
        let t = NOW.to_string();
        let v1 = sign_with(stripped.as_bytes(), &t, PAID_BODY);
        let header = format!("t={t},v1={v1}");
        assert_eq!(verify(&header, PAID_BODY), Err(SigError::Mismatch));
    }

    // Envelope

    #[test]
    fn test_envelope_paid_uses_data_id() {
        let body = format!(
            r#"{{"id":"evt_abc123","type":"checkout.paid","livemode":false,"data":{{"id":"cs_abc123","object":"checkout","metadata":{{"transaction_id":"{}"}}}}}}"#,
            tx_id()
        );
        let event = parse_envelope(body.as_bytes(), QuickPayMode::Test).expect("should parse");

        assert_eq!(event.event_id, "evt_abc123");
        assert_eq!(event.event_type, "checkout.paid");
        assert_eq!(event.kind, EventKind::CheckoutPaid);
        assert_eq!(event.checkout_id.as_deref(), Some(CHECKOUT_ID));
        assert_eq!(event.metadata_transaction_id, Some(tx_id()));
        assert_eq!(event.payment_id, None);
    }

    #[test]
    fn test_envelope_expired_uses_data_id() {
        let body = br#"{"id":"evt_abc123","type":"checkout.expired","livemode":true,"data":{"id":"cs_abc123"}}"#;
        let event = parse_envelope(body, QuickPayMode::Live).expect("should parse");
        assert_eq!(event.kind, EventKind::CheckoutExpired);
        assert_eq!(event.checkout_id.as_deref(), Some(CHECKOUT_ID));
        assert_eq!(event.metadata_transaction_id, None);
    }

    #[test]
    fn test_envelope_bad_metadata_transaction_id_is_none() {
        let body = br#"{"id":"evt_abc123","type":"checkout.paid","livemode":false,"data":{"id":"cs_abc123","metadata":{"transaction_id":"not-a-uuid"}}}"#;
        let event = parse_envelope(body, QuickPayMode::Test).expect("should parse");
        assert_eq!(event.metadata_transaction_id, None);
    }

    #[test]
    fn test_envelope_extra_payment_reads_checkout_and_integer_payment_id() {
        let body = format!(
            r#"{{"id":"evt_abc123","type":"checkout.extra_payment","livemode":false,"data":{{"checkout":{{"id":"cs_abc123","metadata":{{"transaction_id":"{}"}}}},"payment":{{"id":42,"amount":10000}}}}}}"#,
            tx_id()
        );
        let event = parse_envelope(body.as_bytes(), QuickPayMode::Test).expect("should parse");

        assert_eq!(event.kind, EventKind::CheckoutExtraPayment);
        assert_eq!(event.checkout_id.as_deref(), Some(CHECKOUT_ID));
        assert_eq!(event.metadata_transaction_id, Some(tx_id()));
        assert_eq!(event.payment_id, Some(42));
    }

    #[test]
    fn test_envelope_extra_payment_requires_payment_object() {
        let body = br#"{"id":"evt_abc123","type":"checkout.extra_payment","livemode":false,"data":{"checkout":{"id":"cs_abc123"},"payment":42}}"#;
        assert_eq!(
            parse_envelope(body, QuickPayMode::Test).err(),
            Some(EventError::Data)
        );
    }

    #[test]
    fn test_envelope_with_payer_parses_without_payer_fields() {
        let body = br#"{"id":"evt_abc123","type":"checkout.paid","livemode":false,"data":{"id":"cs_abc123","payer":{"name":"Test Payer","email":"payer@example.invalid"}}}"#;
        let event = parse_envelope(body, QuickPayMode::Test).expect("should parse");
        let debug = format!("{event:?}");
        assert!(!debug.contains("Test Payer"));
        assert!(!debug.contains("payer@example.invalid"));
    }

    #[test]
    fn test_envelope_errors() {
        let cases: [(&[u8], EventError); 9] = [
            (b"not json", EventError::Json),
            (br#"{"type":"checkout.paid"}"#, EventError::Json),
            (
                br#"{"id":"ev_abc123","type":"checkout.paid","livemode":false,"data":{"id":"cs_abc123"}}"#,
                EventError::EventId,
            ),
            (
                br#"{"id":"evt_abc-123","type":"checkout.paid","livemode":false,"data":{"id":"cs_abc123"}}"#,
                EventError::EventId,
            ),
            (
                br#"{"id":"evt_abc123","type":"checkout.paid","livemode":true,"data":{"id":"cs_abc123"}}"#,
                EventError::LiveMode,
            ),
            (
                br#"{"id":"evt_abc123","type":"checkout.paid","data":{"id":"cs_abc123"}}"#,
                EventError::LiveMode,
            ),
            (
                br#"{"id":"evt_abc123","type":"checkout.paid","livemode":false,"data":"cs_abc123"}"#,
                EventError::Data,
            ),
            (
                br#"{"id":"evt_abc123","type":"checkout.paid","livemode":false,"data":{"id":"pay_abc123"}}"#,
                EventError::CheckoutId,
            ),
            (
                br#"{"id":"evt_abc123","type":"checkout.extra_payment","livemode":false,"data":{"checkout":{"id":"cs_"},"payment":{"id":1}}}"#,
                EventError::CheckoutId,
            ),
        ];

        for (body, expected) in cases {
            assert_eq!(
                parse_envelope(body, QuickPayMode::Test).err(),
                Some(expected),
                "{}",
                String::from_utf8_lossy(body)
            );
        }
    }

    #[test]
    fn test_envelope_extra_payment_uses_checkout_id_not_data_id() {
        let body = br#"{"id":"evt_abc123","type":"checkout.extra_payment","livemode":false,"data":{"id":"cs_abc123","payment":{"id":1}}}"#;
        assert_eq!(
            parse_envelope(body, QuickPayMode::Test).err(),
            Some(EventError::CheckoutId)
        );
    }

    #[test]
    fn test_envelope_ignorable_events() {
        let cases: [&[u8]; 5] = [
            br#"{"id":"evt_abc123","type":"checkout.paid","livemode":false,"test":true,"data":{}}"#,
            br#"{"id":"evt_abc123","type":"withdrawal.completed","livemode":false,"data":{}}"#,
            br#"{"id":"evt_abc123","type":"something.new","data":{}}"#,
            br#"{"id":"evt_abc123","type":"payout_account.changed","livemode":true,"data":{}}"#,
            br#"{"id":"evt_abc123","type":"checkout.paid","livemode":true,"test":true}"#,
        ];

        for body in cases {
            let event = parse_envelope(body, QuickPayMode::Test).expect("should parse");
            assert_eq!(
                event.kind,
                EventKind::Ignore,
                "{}",
                String::from_utf8_lossy(body)
            );
            assert_eq!(event.checkout_id, None);
        }
    }

    // URL pinning

    #[test]
    fn test_checkout_url_valid_positive() {
        assert!(checkout_url_valid(&checkout_url(), CHECKOUT_ID));
    }

    #[test]
    fn test_checkout_url_valid_negatives() {
        let long = format!("https://quickpayph.com/c/{}", "a".repeat(2048));
        let cases = [
            format!("http://quickpayph.com/c/{CHECKOUT_ID}"),
            format!("https://quickpayph.com.evil.invalid/c/{CHECKOUT_ID}"),
            format!("https://evil.invalid/c/{CHECKOUT_ID}"),
            format!("https://QUICKPAYPH.com/c/{CHECKOUT_ID}"),
            format!("https://quickpayph.com:444/c/{CHECKOUT_ID}"),
            format!("https://quickpayph.com:443/c/{CHECKOUT_ID}"),
            format!("https://user@quickpayph.com/c/{CHECKOUT_ID}"),
            format!("https://user:pass@quickpayph.com/c/{CHECKOUT_ID}"),
            format!("https://quickpayph.com/c/{CHECKOUT_ID}?next=x"),
            format!("https://quickpayph.com/c/{CHECKOUT_ID}#frag"),
            format!("https://quickpayph.com/checkout/{CHECKOUT_ID}"),
            format!("https://quickpayph.com/c/{CHECKOUT_ID}/"),
            "https://quickpayph.com/c/cs_other1".to_string(),
            "not a url".to_string(),
            long,
        ];

        for case in cases {
            assert!(!checkout_url_valid(&case, CHECKOUT_ID), "{case}");
        }
    }

    // validate_created

    #[test]
    fn test_validate_created_accepts_echo() {
        assert_eq!(
            validate_created(&open_checkout(), &create_request(), QuickPayMode::Test),
            Ok(())
        );
    }

    #[test]
    fn test_validate_created_mismatches() {
        let req = create_request();
        let mut wrong_metadata = req.metadata.clone();
        wrong_metadata.recharge_id = Uuid::nil().to_string();

        let cases = [
            (
                QuickPayCheckout {
                    status: "paid".to_string(),
                    ..open_checkout()
                },
                Mismatch::Status,
            ),
            (
                QuickPayCheckout {
                    livemode: true,
                    ..open_checkout()
                },
                Mismatch::LiveMode,
            ),
            (
                QuickPayCheckout {
                    amount: 10_100,
                    ..open_checkout()
                },
                Mismatch::Amount,
            ),
            (
                QuickPayCheckout {
                    currency: "USD".to_string(),
                    ..open_checkout()
                },
                Mismatch::Currency,
            ),
            (
                QuickPayCheckout {
                    metadata: Some(wrong_metadata),
                    ..open_checkout()
                },
                Mismatch::Metadata,
            ),
            (
                QuickPayCheckout {
                    metadata: None,
                    ..open_checkout()
                },
                Mismatch::Metadata,
            ),
            (
                QuickPayCheckout {
                    reference: Some(Uuid::nil().to_string()),
                    ..open_checkout()
                },
                Mismatch::Reference,
            ),
            (
                QuickPayCheckout {
                    reference: None,
                    ..open_checkout()
                },
                Mismatch::Reference,
            ),
            (
                QuickPayCheckout {
                    id: "chk_abc123".to_string(),
                    ..open_checkout()
                },
                Mismatch::Id,
            ),
            (
                QuickPayCheckout {
                    url: Some("https://evil.invalid/c/cs_abc123".to_string()),
                    ..open_checkout()
                },
                Mismatch::Url,
            ),
            (
                QuickPayCheckout {
                    url: None,
                    ..open_checkout()
                },
                Mismatch::Url,
            ),
        ];

        for (checkout, expected) in cases {
            assert_eq!(
                validate_created(&checkout, &req, QuickPayMode::Test),
                Err(expected)
            );
        }
    }

    // validate_paid

    #[test]
    fn test_validate_paid_accepts_matching_checkout() {
        assert_eq!(
            validate_paid(&paid_checkout(), &pending_row(), QuickPayMode::Test),
            Ok(())
        );
    }

    #[test]
    fn test_validate_paid_mismatches() {
        let cases = [
            (
                open_checkout(),
                pending_row(),
                QuickPayMode::Test,
                Mismatch::Status,
            ),
            (
                QuickPayCheckout {
                    amount: 10_100,
                    ..paid_checkout()
                },
                pending_row(),
                QuickPayMode::Test,
                Mismatch::Amount,
            ),
            (
                paid_checkout(),
                QuickPayTransactionRow {
                    transaction_price: 99.0,
                    ..pending_row()
                },
                QuickPayMode::Test,
                Mismatch::Amount,
            ),
            (
                QuickPayCheckout {
                    currency: "USD".to_string(),
                    ..paid_checkout()
                },
                pending_row(),
                QuickPayMode::Test,
                Mismatch::Currency,
            ),
            (
                paid_checkout(),
                QuickPayTransactionRow {
                    provider_live_mode: Some(true),
                    ..pending_row()
                },
                QuickPayMode::Live,
                Mismatch::LiveMode,
            ),
            (
                paid_checkout(),
                QuickPayTransactionRow {
                    provider_live_mode: Some(true),
                    ..pending_row()
                },
                QuickPayMode::Test,
                Mismatch::LiveMode,
            ),
            (
                paid_checkout(),
                QuickPayTransactionRow {
                    provider_live_mode: None,
                    ..pending_row()
                },
                QuickPayMode::Test,
                Mismatch::LiveMode,
            ),
            (
                QuickPayCheckout {
                    metadata: Some(QuickPayMetadata {
                        transaction_id: Uuid::nil().to_string(),
                        recharge_id: recharge_id().to_string(),
                    }),
                    ..paid_checkout()
                },
                pending_row(),
                QuickPayMode::Test,
                Mismatch::Metadata,
            ),
            (
                QuickPayCheckout {
                    reference: Some(Uuid::nil().to_string()),
                    ..paid_checkout()
                },
                pending_row(),
                QuickPayMode::Test,
                Mismatch::Reference,
            ),
            (
                paid_checkout(),
                QuickPayTransactionRow {
                    provider_checkout_id: Some("cs_other1".to_string()),
                    ..pending_row()
                },
                QuickPayMode::Test,
                Mismatch::Id,
            ),
            (
                paid_checkout(),
                QuickPayTransactionRow {
                    provider_checkout_id: None,
                    ..pending_row()
                },
                QuickPayMode::Test,
                Mismatch::Id,
            ),
        ];

        for (checkout, row, mode, expected) in cases {
            assert_eq!(validate_paid(&checkout, &row, mode), Err(expected));
        }
    }

    // classify

    #[test]
    fn test_classify_created() {
        let body = checkout_json(&open_checkout());
        let expected = CreateOutcome::Created(CreatedCheckout {
            id: CHECKOUT_ID.to_string(),
            url: checkout_url(),
            expires_at: Some("2026-12-07T10:30:00Z".to_string()),
            livemode: false,
        });

        assert_eq!(
            classify_with(Some(201), &HeaderMap::new(), Some(&body)),
            expected
        );
        assert_eq!(
            classify_with(Some(200), &replay_headers(&["true"]), Some(&body)),
            expected
        );
    }

    #[test]
    fn test_classify_200_without_single_replay_header_is_ambiguous() {
        let body = checkout_json(&open_checkout());
        for headers in [
            HeaderMap::new(),
            replay_headers(&["false"]),
            replay_headers(&["true", "true"]),
        ] {
            assert_eq!(
                classify_with(Some(200), &headers, Some(&body)),
                CreateOutcome::Ambiguous
            );
        }
    }

    #[test]
    fn test_classify_invalid_created_body_is_ambiguous() {
        let mismatched = checkout_json(&QuickPayCheckout {
            amount: 20_000,
            ..open_checkout()
        });
        let cases: [Option<&[u8]>; 3] = [None, Some(b"not json"), Some(&mismatched)];
        for body in cases {
            assert_eq!(
                classify_with(Some(201), &HeaderMap::new(), body),
                CreateOutcome::Ambiguous
            );
        }
    }

    #[test]
    fn test_classify_other_2xx_is_ambiguous() {
        let body = checkout_json(&open_checkout());
        assert_eq!(
            classify_with(Some(202), &HeaderMap::new(), Some(&body)),
            CreateOutcome::Ambiguous
        );
    }

    #[test]
    fn test_classify_409() {
        assert_eq!(
            classify_with(
                Some(409),
                &HeaderMap::new(),
                Some(br#"{"error":"in_progress"}"#)
            ),
            CreateOutcome::Ambiguous
        );
        assert_eq!(
            classify_with(
                Some(409),
                &HeaderMap::new(),
                Some(br#"{"error":{"code":"idempotency_mismatch"}}"#)
            ),
            CreateOutcome::Rejected {
                status: 409,
                code: Some("idempotency_mismatch"),
            }
        );
    }

    #[test]
    fn test_classify_4xx_rejected_with_mapped_code() {
        let cases: [(u16, &[u8], Option<&str>); 6] = [
            (
                400,
                br#"{"error":"amount_too_small"}"#,
                Some("amount_too_small"),
            ),
            (
                401,
                br#"{"error":{"code":"invalid_api_key"}}"#,
                Some("invalid_api_key"),
            ),
            (
                403,
                br#"{"error":"insufficient_scope"}"#,
                Some("insufficient_scope"),
            ),
            (404, br#"{"error":"not_found"}"#, Some("not_found")),
            (422, br#"{"error":"some_new_code"}"#, None),
            (400, b"<html>bad request</html>", None),
        ];

        for (status, body, code) in cases {
            assert_eq!(
                classify_with(Some(status), &HeaderMap::new(), Some(body)),
                CreateOutcome::Rejected { status, code },
                "{status}"
            );
        }
        assert_eq!(
            classify_with(Some(400), &HeaderMap::new(), None),
            CreateOutcome::Rejected {
                status: 400,
                code: None,
            }
        );
    }

    #[test]
    fn test_classify_ambiguous_statuses() {
        for status in [None, Some(429), Some(500), Some(502), Some(503), Some(302)] {
            assert_eq!(
                classify_with(
                    status,
                    &HeaderMap::new(),
                    Some(br#"{"error":"rate_limited"}"#)
                ),
                CreateOutcome::Ambiguous,
                "{status:?}"
            );
        }
    }

    #[test]
    fn test_error_code_ignores_oversized_body() {
        let mut body = br#"{"error":"not_found","pad":""#.to_vec();
        body.extend(std::iter::repeat_n(b'x', ERROR_BODY_LIMIT));
        body.extend_from_slice(br#""}"#);
        assert_eq!(error_code(&body), None);
    }

    // price_to_centavos

    #[test]
    fn test_price_to_centavos() {
        assert_eq!(price_to_centavos(100.0), Ok(10_000));
        assert_eq!(price_to_centavos(50_000.0), Ok(5_000_000));
        assert_eq!(price_to_centavos(1_500.0), Ok(150_000));

        for amount in [
            99.0,
            100.50,
            50_001.0,
            f64::NAN,
            -100.0,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ] {
            assert_eq!(price_to_centavos(amount), Err(PriceError), "{amount}");
        }
    }

    // settle_action

    #[test]
    fn test_settle_action_table() {
        let mismatch = Err(Mismatch::Amount);
        let cases = [
            (0, "paid", Ok(()), SettleAction::Complete),
            (2, "paid", Ok(()), SettleAction::Complete),
            (1, "paid", Ok(()), SettleAction::AlreadyCredited),
            (
                0,
                "paid",
                mismatch,
                SettleAction::Mismatch(Mismatch::Amount),
            ),
            (
                1,
                "paid",
                mismatch,
                SettleAction::Mismatch(Mismatch::Amount),
            ),
            (
                2,
                "paid",
                mismatch,
                SettleAction::Mismatch(Mismatch::Amount),
            ),
            (0, "expired", Ok(()), SettleAction::Expire),
            (1, "expired", Ok(()), SettleAction::Nothing),
            (2, "expired", Ok(()), SettleAction::Nothing),
            (0, "open", Ok(()), SettleAction::LeaveOpen),
            (1, "open", Ok(()), SettleAction::LeaveOpen),
            (2, "open", Ok(()), SettleAction::LeaveOpen),
            (0, "cancelled", Ok(()), SettleAction::Nothing),
            (1, "", Ok(()), SettleAction::Nothing),
        ];

        for (row_status, checkout_status, paid_check, expected) in cases {
            assert_eq!(
                settle_action(row_status, checkout_status, paid_check),
                expected,
                "{row_status} {checkout_status}"
            );
        }
    }

    #[test]
    fn test_valid_provider_id() {
        assert!(valid_provider_id("cs_a", "cs_"));
        assert!(valid_provider_id(
            &("cs_".to_string() + &"A".repeat(64)),
            "cs_"
        ));
        assert!(!valid_provider_id("cs_", "cs_"));
        assert!(!valid_provider_id(
            &("cs_".to_string() + &"A".repeat(65)),
            "cs_"
        ));
        assert!(!valid_provider_id("cs_abc/123", "cs_"));
        assert!(!valid_provider_id("evt_abc123", "cs_"));
    }

    #[test]
    fn test_mismatch_as_str() {
        assert_eq!(Mismatch::LiveMode.as_str(), "livemode");
        assert_eq!(Mismatch::Url.as_str(), "url");
    }
}
