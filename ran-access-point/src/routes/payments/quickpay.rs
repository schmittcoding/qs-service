//! QuickPay PH webhook (payment type 5). Authenticated by the `QuickPay-Signature` HMAC only.

use std::sync::Arc;

use actix_web::{http::StatusCode, post, web, HttpRequest, HttpResponse};
use chrono::Utc;
use ran_db_core::webmanager::quickpay::WebQuickPayTrait;
use ran_models::payments::quickpay::QuickPayWebhookAck;
use serde_json::json;

use crate::{
    database::DBState,
    services::quickpay::{
        settle::{
            alert_extra_payment, alert_mismatch, settle_checkout, Outcome, SettleError, Settled,
        },
        verify::{parse_envelope, verify_signature, EventKind},
    },
    states::AppState,
};

/// Width of `QuickPayWebhookEvent.EventType`.
const EVENT_TYPE_LIMIT: usize = 80;

/// QuickPay error body: `{"status":"error","error_code":…,"message":…}`.
pub(super) fn quickpay_error(status: StatusCode, error_code: &str, message: &str) -> HttpResponse {
    HttpResponse::build(status).json(json!({
        "status": "error",
        "error_code": error_code,
        "message": message
    }))
}

fn not_configured() -> HttpResponse {
    quickpay_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "quickpay_not_configured",
        "QuickPay is not configured",
    )
}

fn processing_failed(status: StatusCode) -> HttpResponse {
    quickpay_error(status, "processing_failed", "Processing failed")
}

fn ack(duplicate: Option<bool>) -> HttpResponse {
    HttpResponse::Ok().json(QuickPayWebhookAck {
        received: true,
        duplicate,
    })
}

fn truncate_event_type(event_type: &str) -> &str {
    match event_type.char_indices().nth(EVENT_TYPE_LIMIT) {
        Some((end, _)) => &event_type[..end],
        None => event_type,
    }
}

/// Receives signed QuickPay events. The signature is checked before any JSON parsing, and a
/// checkout is credited only after it is re-read from QuickPay and verified.
#[utoipa::path(
    post,
    path = "/api/v1/payments/webhook/quickpay",
    tag = "Payments",
    params(
        ("QuickPay-Signature" = String, Header, description = "t=<unix>,v1=<hex>; HMAC-SHA256 of `t.body` keyed with the webhook secret")
    ),
    request_body(content = String, content_type = "application/octet-stream", description = "Raw signed QuickPay event JSON (max 256 KiB)"),
    responses(
        (status = 200, description = "Event received, duplicate or ignored", body = QuickPayWebhookAck),
        (status = 400, description = "invalid_payment_event", body = serde_json::Value),
        (status = 401, description = "invalid_payment_signature", body = serde_json::Value),
        (status = 413, description = "Body over 256 KiB"),
        (status = 429, description = "Too many requests", body = serde_json::Value),
        (status = 500, description = "processing_failed (database error or unusable QuickPay checkout response); QuickPay retries", body = serde_json::Value),
        (status = 503, description = "quickpay_not_configured, or processing_failed on a QuickPay outage; QuickPay retries", body = serde_json::Value)
    )
)]
#[post("")]
pub async fn quickpay_webhook(
    req: HttpRequest,
    body: web::Bytes,
    db: web::Data<Arc<DBState>>,
    state: web::Data<Arc<AppState>>,
) -> HttpResponse {
    let Some(client) = state.quickpay.as_ref() else {
        return not_configured();
    };

    let signatures: Vec<&[u8]> = req
        .headers()
        .get_all("quickpay-signature")
        .map(|value| value.as_bytes())
        .collect();
    if let Err(reason) = verify_signature(
        &signatures,
        &body,
        client.webhook_secret(),
        Utc::now().timestamp(),
    ) {
        tracing::debug!(?reason, "QuickPay webhook signature rejected");
        return quickpay_error(
            StatusCode::UNAUTHORIZED,
            "invalid_payment_signature",
            "Invalid signature",
        );
    }

    let event = match parse_envelope(&body, client.mode()) {
        Ok(event) => event,
        Err(reason) => {
            tracing::debug!(?reason, "QuickPay webhook event rejected");
            return quickpay_error(
                StatusCode::BAD_REQUEST,
                "invalid_payment_event",
                "Invalid event",
            );
        }
    };

    if event.kind == EventKind::Ignore {
        if let Err(err) = db
            .web_db
            .record_quickpay_webhook_event(
                &event.event_id,
                truncate_event_type(&event.event_type),
                None,
                None,
                Outcome::Ignored.as_str(),
            )
            .await
        {
            tracing::error!(event_id = %event.event_id, "Failed to record ignored QuickPay event: {err:#}");
        }
        return ack(None);
    }

    let checkout_id = event.checkout_id.as_deref();
    match db
        .web_db
        .record_quickpay_webhook_event(
            &event.event_id,
            &event.event_type,
            checkout_id,
            event.metadata_transaction_id,
            "processing",
        )
        .await
    {
        Ok(true) => return ack(Some(true)),
        Ok(false) => {}
        Err(err) => {
            tracing::error!(event_id = %event.event_id, "Failed to record QuickPay event: {err:#}");
            return processing_failed(StatusCode::INTERNAL_SERVER_ERROR);
        }
    }

    let result = match (event.kind, checkout_id) {
        (EventKind::CheckoutExtraPayment, Some(checkout_id)) => {
            tracing::warn!(
                event_id = %event.event_id,
                checkout_id,
                payment_id = ?event.payment_id,
                "QuickPay extra payment received; refund by hand"
            );
            alert_extra_payment(checkout_id, event.payment_id);
            Ok(Settled {
                outcome: Outcome::ExtraPayment,
                transaction_id: None,
                mismatch: None,
            })
        }
        (EventKind::CheckoutPaid | EventKind::CheckoutExpired, Some(checkout_id)) => {
            settle_checkout(
                &db.web_db,
                &state,
                client,
                checkout_id,
                event.metadata_transaction_id,
            )
            .await
        }
        _ => Ok(Settled {
            outcome: Outcome::Ignored,
            transaction_id: None,
            mismatch: None,
        }),
    };

    match result {
        Ok(settled) => {
            if let (Some(mismatch), Some(transaction_id), Some(checkout_id)) =
                (settled.mismatch, settled.transaction_id, checkout_id)
            {
                alert_mismatch(transaction_id, checkout_id, mismatch);
            }

            if let Err(err) = db
                .web_db
                .set_quickpay_webhook_event_outcome(
                    &event.event_id,
                    settled.outcome.as_str(),
                    settled.transaction_id,
                )
                .await
            {
                tracing::error!(
                    event_id = %event.event_id,
                    outcome = settled.outcome.as_str(),
                    "Failed to store QuickPay event outcome: {err:#}"
                );
            }

            tracing::info!(
                event_id = %event.event_id,
                checkout_id = checkout_id.unwrap_or_default(),
                outcome = settled.outcome.as_str(),
                "QuickPay webhook processed"
            );
            ack(None)
        }
        Err(err) => {
            tracing::error!(
                event_id = %event.event_id,
                checkout_id = checkout_id.unwrap_or_default(),
                "QuickPay webhook processing failed: {err}"
            );

            if let Err(store_err) = db
                .web_db
                .set_quickpay_webhook_event_outcome(&event.event_id, Outcome::Failed.as_str(), None)
                .await
            {
                tracing::error!(
                    event_id = %event.event_id,
                    "Failed to mark QuickPay event as failed: {store_err:#}"
                );
            }

            let status = match err {
                SettleError::Provider(reason) if reason.is_outage() => {
                    StatusCode::SERVICE_UNAVAILABLE
                }
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            };
            processing_failed(status)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_truncate_event_type() {
        assert_eq!(truncate_event_type("checkout.paid"), "checkout.paid");

        let exact = "a".repeat(EVENT_TYPE_LIMIT);
        assert_eq!(truncate_event_type(&exact), exact);

        let long = "a".repeat(EVENT_TYPE_LIMIT + 5);
        assert_eq!(truncate_event_type(&long).len(), EVENT_TYPE_LIMIT);

        let multibyte = "é".repeat(EVENT_TYPE_LIMIT + 1);
        assert_eq!(
            truncate_event_type(&multibyte).chars().count(),
            EVENT_TYPE_LIMIT
        );
    }

    #[test]
    fn test_openapi_documents_payments_paths() {
        use utoipa::OpenApi;

        let doc =
            serde_json::to_value(crate::openapi::ApiDoc::openapi()).expect("should serialize");
        let paths = &doc["paths"];

        let webhook = &paths["/api/v1/payments/webhook/quickpay"]["post"];
        assert!(webhook.is_object());
        assert!(webhook.get("security").is_none(), "webhook is public");
        assert!(webhook["responses"]["503"].is_object());

        let transaction = &paths["/api/v1/payments/transaction/{id}"]["post"];
        assert_eq!(transaction["security"][0]["cookie_session"], json!([]));
        assert!(transaction["responses"]["502"].is_object());

        assert!(paths["/api/v1/payments/get-recharge-info"]["get"].is_object());
        assert!(
            paths["/api/v1/payments/get-recharge-info/{id}"]["get"]["responses"]["404"].is_object()
        );

        let schemas = &doc["components"]["schemas"];
        for name in [
            "QuickPayCheckoutResponse",
            "QuickPayWebhookAck",
            "RechargeInfo",
            "TransactionPayload",
        ] {
            assert!(schemas[name].is_object(), "{name}");
        }
    }
}
