//! Shared QuickPay settlement, used by the webhook and the reconcile job.
//!
//! Nothing is credited before the checkout is re-read from QuickPay and verified.

use std::{collections::HashMap, fmt};

use chrono::Utc;
use ran_db_core::webmanager::{quickpay::WebQuickPayTrait, user::cache::invalidate_profile, WebDB};
use ran_models::payments::quickpay::QuickPayTransactionRow;
use serde_json::json;
use uuid::Uuid;

use super::{
    verify::{self, Mismatch, SettleAction},
    QuickPayClient, RetrieveError,
};
use crate::{services::discord::send_embed, states::AppState};

const ALERT_COLOR: u32 = 0xE67E22;
const CREDIT_COLOR: u32 = 0x2ECC71;

/// Webhook event outcome, stored in `QuickPayWebhookEvent.Outcome`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Credited,
    AlreadyCredited,
    LeftOpen,
    Expired,
    Mismatch,
    ExtraPayment,
    UnknownCheckout,
    UnboundCheckout,
    Ignored,
    Failed,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Credited => "credited",
            Outcome::AlreadyCredited => "already_credited",
            Outcome::LeftOpen => "left_open",
            Outcome::Expired => "expired",
            Outcome::Mismatch => "mismatch",
            Outcome::ExtraPayment => "extra_payment",
            Outcome::UnknownCheckout => "unknown_checkout",
            Outcome::UnboundCheckout => "unbound_checkout",
            Outcome::Ignored => "ignored",
            Outcome::Failed => "failed",
        }
    }
}

/// Result of a settle attempt. `mismatch` is set only for `Outcome::Mismatch`; the caller alerts.
#[derive(Debug)]
pub struct Settled {
    pub outcome: Outcome,
    pub transaction_id: Option<Uuid>,
    pub mismatch: Option<Mismatch>,
}

impl Settled {
    fn new(outcome: Outcome, transaction_id: Option<Uuid>) -> Self {
        Self {
            outcome,
            transaction_id,
            mismatch: None,
        }
    }
}

/// A failure that should be retried: the webhook answers 5xx, the job skips the row.
#[derive(Debug)]
pub enum SettleError {
    Db(anyhow::Error),
    Provider(RetrieveError),
}

impl fmt::Display for SettleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SettleError::Db(err) => write!(f, "database error: {err:#}"),
            SettleError::Provider(err) => write!(f, "QuickPay checkout lookup failed: {err:?}"),
        }
    }
}

/// Settles the transaction bound to `checkout_id`.
///
/// When no transaction is bound, the outcome is `UnboundCheckout` if the metadata names a
/// type-5 transaction without a checkout, otherwise `UnknownCheckout`. Both are alerted and
/// never auto-bound.
pub async fn settle_checkout(
    web_db: &WebDB,
    state: &AppState,
    client: &QuickPayClient,
    checkout_id: &str,
    metadata_transaction_id: Option<Uuid>,
) -> Result<Settled, SettleError> {
    let row = web_db
        .get_quickpay_transaction_by_checkout(checkout_id)
        .await
        .map_err(SettleError::Db)?;

    if let Some(row) = row {
        return settle_row(web_db, state, client, &row).await;
    }

    let unbound = match metadata_transaction_id {
        Some(transaction_id) => web_db
            .get_quickpay_transaction(transaction_id)
            .await
            .map_err(SettleError::Db)?
            .is_some_and(|row| row.provider_checkout_id.is_none()),
        None => false,
    };

    let settled = if unbound {
        Settled::new(Outcome::UnboundCheckout, metadata_transaction_id)
    } else {
        Settled::new(Outcome::UnknownCheckout, None)
    };

    tracing::warn!(
        checkout_id,
        metadata_transaction_id = ?metadata_transaction_id,
        outcome = settled.outcome.as_str(),
        "QuickPay checkout is not bound to any transaction"
    );
    let metadata = metadata_transaction_id
        .map(|id| id.to_string())
        .unwrap_or_else(|| "none".to_string());
    send_alert(
        "QuickPay Checkout Not Bound",
        format!(
            "**Checkout ID:** {checkout_id}\n**Metadata Transaction ID:** {metadata}\n**Outcome:** {}\nResolve by hand; checkouts are never auto-bound.",
            settled.outcome.as_str()
        ),
    );

    Ok(settled)
}

/// Re-reads the row's checkout from QuickPay and applies the settle decision table.
pub async fn settle_row(
    web_db: &WebDB,
    state: &AppState,
    client: &QuickPayClient,
    row: &QuickPayTransactionRow,
) -> Result<Settled, SettleError> {
    let transaction_id = Some(row.transaction_id);
    let Some(checkout_id) = row.provider_checkout_id.as_deref() else {
        return Ok(Settled::new(Outcome::Ignored, transaction_id));
    };

    let checkout = client
        .retrieve_checkout(checkout_id)
        .await
        .map_err(SettleError::Provider)?;

    let paid_check = if checkout.status == "paid" {
        verify::validate_paid(&checkout, row, client.mode())
    } else {
        Ok(())
    };

    match verify::settle_action(row.transaction_status, &checkout.status, paid_check) {
        SettleAction::Complete => {
            let result = web_db
                .complete_quickpay_transaction(row.transaction_id, checkout_id)
                .await
                .map_err(SettleError::Db)?;

            if result.affected_rows == 1 {
                after_credit(state, row, checkout_id).await;
                Ok(Settled::new(Outcome::Credited, transaction_id))
            } else {
                Ok(Settled::new(Outcome::AlreadyCredited, transaction_id))
            }
        }
        SettleAction::AlreadyCredited => Ok(Settled::new(Outcome::AlreadyCredited, transaction_id)),
        SettleAction::Expire => {
            let affected = web_db
                .expire_quickpay_transaction(row.transaction_id, checkout_id)
                .await
                .map_err(SettleError::Db)?;

            let outcome = if affected == 1 {
                Outcome::Expired
            } else {
                Outcome::Ignored
            };
            Ok(Settled::new(outcome, transaction_id))
        }
        SettleAction::LeaveOpen => Ok(Settled::new(Outcome::LeftOpen, transaction_id)),
        SettleAction::Mismatch(mismatch) => {
            tracing::error!(
                transaction_id = %row.transaction_id,
                checkout_id,
                field = mismatch.as_str(),
                "QuickPay checkout failed verification; not credited"
            );
            Ok(Settled {
                outcome: Outcome::Mismatch,
                transaction_id,
                mismatch: Some(mismatch),
            })
        }
        SettleAction::Nothing => {
            tracing::info!(
                transaction_id = %row.transaction_id,
                checkout_id,
                row_status = row.transaction_status,
                checkout_status = checkout.status.as_str(),
                "QuickPay checkout needs no action"
            );
            Ok(Settled::new(Outcome::Ignored, transaction_id))
        }
    }
}

/// Runs once per credit (`AffectedRows == 1`): clears the user's caches and posts to Discord.
pub async fn after_credit(state: &AppState, row: &QuickPayTransactionRow, checkout_id: &str) {
    invalidate_profile(row.user_num);
    clear_recharge_logs(&mut *state.transaction_cache.lock().await, row.user_num);

    tracing::info!(
        transaction_id = %row.transaction_id,
        checkout_id,
        "QuickPay payment verified and credited"
    );

    send_embed_alert(
        "QuickPay Payment Credited",
        format!(
            "**Transaction ID:** {}\n**Username:** {}\n**Price:** ₱{:.2}\n**Points:** {}\n**Checkout ID:** {checkout_id}",
            row.transaction_id, row.user_name, row.transaction_price, row.transaction_amount
        ),
        CREDIT_COLOR,
    );
}

/// Removes every cached `recharge_logs_{user_num}_{page}_{limit}` entry for one user.
fn clear_recharge_logs<V>(cache: &mut HashMap<String, V>, user_num: i64) {
    let prefix = format!("recharge_logs_{user_num}_");
    cache.retain(|key, _| !key.starts_with(&prefix));
}

/// Posts an alert to `DISCORD_TRANSACTION_WEBHOOK` in the background. Skipped when unset.
pub fn send_alert(title: &str, description: String) {
    send_embed_alert(title, description, ALERT_COLOR);
}

fn send_embed_alert(title: &str, description: String, color: u32) {
    let Some(webhook_url) = std::env::var("DISCORD_TRANSACTION_WEBHOOK")
        .ok()
        .filter(|url| !url.is_empty())
    else {
        tracing::warn!("DISCORD_TRANSACTION_WEBHOOK is not set; QuickPay Discord alert skipped");
        return;
    };

    let embed = json!({
        "title": title,
        "description": description,
        "color": color,
        "timestamp": Utc::now().to_rfc3339(),
        "footer": {
            "text": "RAN Online GS"
        }
    });

    tokio::spawn(async move {
        let _ = send_embed(&webhook_url, embed).await;
    });
}

/// Alerts a paid checkout that failed verification. Carries ids only.
pub fn alert_mismatch(transaction_id: Uuid, checkout_id: &str, mismatch: Mismatch) {
    send_alert(
        "QuickPay Verification Mismatch",
        format!(
            "**Transaction ID:** {transaction_id}\n**Checkout ID:** {checkout_id}\n**Field:** {}\nNot credited; check the checkout in the QuickPay dashboard.",
            mismatch.as_str()
        ),
    );
}

/// Alerts an extra payment on an already used checkout. It is never credited.
pub fn alert_extra_payment(checkout_id: &str, payment_id: Option<i64>) {
    let payment = payment_id
        .map(|id| id.to_string())
        .unwrap_or_else(|| "unknown".to_string());
    send_alert(
        "QuickPay Extra Payment",
        format!(
            "QuickPay extra payment on checkout {checkout_id} (payment {payment}): refund by hand in the QuickPay dashboard."
        ),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_outcome_as_str() {
        let cases = [
            (Outcome::Credited, "credited"),
            (Outcome::AlreadyCredited, "already_credited"),
            (Outcome::LeftOpen, "left_open"),
            (Outcome::Expired, "expired"),
            (Outcome::Mismatch, "mismatch"),
            (Outcome::ExtraPayment, "extra_payment"),
            (Outcome::UnknownCheckout, "unknown_checkout"),
            (Outcome::UnboundCheckout, "unbound_checkout"),
            (Outcome::Ignored, "ignored"),
            (Outcome::Failed, "failed"),
        ];

        for (outcome, expected) in cases {
            assert_eq!(outcome.as_str(), expected);
            assert!(outcome.as_str().len() <= 50, "fits Outcome NVARCHAR(50)");
        }
    }

    #[test]
    fn test_clear_recharge_logs_removes_only_that_user() {
        let mut cache: HashMap<String, ()> = HashMap::from([
            ("recharge_logs_12_1_10".to_string(), ()),
            ("recharge_logs_12_2_10".to_string(), ()),
            ("recharge_logs_123_1_10".to_string(), ()),
            ("recharge_logs_1_1_10".to_string(), ()),
            ("other_12_1_10".to_string(), ()),
        ]);

        clear_recharge_logs(&mut cache, 12);

        let mut keys: Vec<&str> = cache.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "other_12_1_10",
                "recharge_logs_123_1_10",
                "recharge_logs_1_1_10"
            ]
        );
    }

    #[test]
    fn test_settle_error_display_has_no_provider_body() {
        let err = SettleError::Provider(RetrieveError::Rejected(404));
        assert_eq!(
            err.to_string(),
            "QuickPay checkout lookup failed: Rejected(404)"
        );

        let err = SettleError::Db(anyhow::anyhow!("Query execution failed"));
        assert_eq!(err.to_string(), "database error: Query execution failed");
    }
}
