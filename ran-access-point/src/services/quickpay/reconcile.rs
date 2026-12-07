//! Background job that settles bound QuickPay checkouts whose webhook was missed.

use std::{collections::HashSet, sync::Arc, time::Duration};

use ran_db_core::webmanager::{quickpay::WebQuickPayTrait, WebDB};
use tokio::time::sleep;
use tracing::{debug, error, info};
use uuid::Uuid;

use super::settle::{alert_mismatch, settle_row};
use crate::states::AppState;

const INTERVAL_SECS: u64 = 30;
const BATCH_LIMIT: i32 = 10;
const MIN_AGE_SECS: i32 = 60;
/// Bound on the in-memory set of already alerted mismatches.
const ALERTED_CAP: usize = 1000;

/// Polls pending type-5 checkouts every 30 s and settles them. Exits when QuickPay is not configured.
pub fn spawn_quickpay_reconcile(web_db: Arc<WebDB>, app_state: Arc<AppState>) {
    tokio::spawn(async move {
        info!("QuickPay reconcile job started — checking every {INTERVAL_SECS}s");

        // A mismatched row stays pending and is polled again, so alert it once per process.
        let mut alerted: HashSet<Uuid> = HashSet::new();

        loop {
            sleep(Duration::from_secs(INTERVAL_SECS)).await;

            let Some(client) = app_state.quickpay.as_ref() else {
                return;
            };

            let rows = match web_db
                .get_quickpay_pending_checkouts(BATCH_LIMIT, MIN_AGE_SECS)
                .await
            {
                Ok(rows) => rows,
                Err(err) => {
                    error!("Failed to fetch pending QuickPay checkouts: {err:#}");
                    continue;
                }
            };

            for row in rows {
                let checkout_id = row.provider_checkout_id.as_deref().unwrap_or_default();

                match settle_row(&web_db, &app_state, client, &row).await {
                    Ok(settled) => {
                        if let Some(mismatch) = settled.mismatch {
                            if first_alert(&mut alerted, row.transaction_id) {
                                alert_mismatch(row.transaction_id, checkout_id, mismatch);
                            }
                        }
                        debug!(
                            transaction_id = %row.transaction_id,
                            checkout_id,
                            outcome = settled.outcome.as_str(),
                            "QuickPay checkout reconciled"
                        );
                    }
                    Err(err) => {
                        error!(
                            transaction_id = %row.transaction_id,
                            checkout_id,
                            "QuickPay reconcile skipped a checkout: {err}"
                        );
                    }
                }
            }
        }
    });
}

/// Returns `true` the first time `transaction_id` is seen. The set is cleared once it reaches the cap.
fn first_alert(alerted: &mut HashSet<Uuid>, transaction_id: Uuid) -> bool {
    if alerted.contains(&transaction_id) {
        return false;
    }
    if alerted.len() >= ALERTED_CAP {
        alerted.clear();
    }
    alerted.insert(transaction_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_first_alert_only_once_per_transaction() {
        let mut alerted = HashSet::new();
        let first = Uuid::from_u128(1);
        let second = Uuid::from_u128(2);

        assert!(first_alert(&mut alerted, first));
        assert!(!first_alert(&mut alerted, first));
        assert!(first_alert(&mut alerted, second));
        assert!(!first_alert(&mut alerted, second));
    }

    #[test]
    fn test_first_alert_clears_at_cap() {
        let mut alerted: HashSet<Uuid> = (0..ALERTED_CAP as u128).map(Uuid::from_u128).collect();

        assert!(!first_alert(&mut alerted, Uuid::from_u128(0)));
        assert!(first_alert(&mut alerted, Uuid::from_u128(u128::MAX)));
        assert_eq!(alerted.len(), 1);
    }
}
