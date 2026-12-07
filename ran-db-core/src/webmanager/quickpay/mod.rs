use super::WebDB;
use anyhow::{anyhow, Context, Result};
use ran_models::payments::quickpay::{QuickPayCompleteResult, QuickPayTransactionRow};
use tiberius::Row;
use tracing::error;
use uuid::Uuid;

fn parse_quickpay_row(row: &Row) -> Result<QuickPayTransactionRow> {
    Ok(QuickPayTransactionRow {
        transaction_id: row
            .try_get::<Uuid, _>("TransactionID")
            .context("Failed to read TransactionID")?
            .ok_or_else(|| anyhow!("TransactionID is NULL"))?,
        user_num: row
            .try_get::<i64, _>("UserNum")
            .context("Failed to read UserNum")?
            .ok_or_else(|| anyhow!("UserNum is NULL"))?,
        user_name: row
            .try_get::<&str, _>("UserName")
            .context("Failed to read UserName")?
            .ok_or_else(|| anyhow!("UserName is NULL"))?
            .to_string(),
        transaction_type: row
            .try_get::<i16, _>("TransactionType")
            .context("Failed to read TransactionType")?
            .ok_or_else(|| anyhow!("TransactionType is NULL"))?,
        transaction_price: row
            .try_get::<f64, _>("TransactionPrice")
            .context("Failed to read TransactionPrice")?
            .ok_or_else(|| anyhow!("TransactionPrice is NULL"))?,
        transaction_amount: row
            .try_get::<f64, _>("TransactionAmount")
            .context("Failed to read TransactionAmount")?
            .ok_or_else(|| anyhow!("TransactionAmount is NULL"))?,
        transaction_status: row
            .try_get::<i16, _>("TransactionStatus")
            .context("Failed to read TransactionStatus")?
            .ok_or_else(|| anyhow!("TransactionStatus is NULL"))?,
        provider_checkout_id: row
            .try_get::<&str, _>("ProviderCheckoutID")
            .context("Failed to read ProviderCheckoutID")?
            .map(|s| s.to_string()),
        provider_live_mode: row
            .try_get::<bool, _>("ProviderLiveMode")
            .context("Failed to read ProviderLiveMode")?,
    })
}

fn parse_affected_rows(row: Option<Row>, proc_name: &str) -> Result<i32> {
    let row = row.ok_or_else(|| anyhow!("{proc_name} returned no row"))?;
    row.try_get::<i32, _>("AffectedRows")
        .context("Failed to read AffectedRows")?
        .ok_or_else(|| anyhow!("AffectedRows is NULL"))
}

/// QuickPay hosted checkout persistence (payment type 5) on `WebTransaction`
/// and `QuickPayWebhookEvent`.
#[async_trait::async_trait]
pub trait WebQuickPayTrait {
    /// Binds a provider checkout to a pending type-5 transaction. Returns the affected row count.
    async fn attach_quickpay_checkout(
        &self,
        transaction_id: Uuid,
        checkout_id: &str,
        live_mode: bool,
    ) -> Result<i32>;

    async fn get_quickpay_transaction(
        &self,
        transaction_id: Uuid,
    ) -> Result<Option<QuickPayTransactionRow>>;

    async fn get_quickpay_transaction_by_checkout(
        &self,
        checkout_id: &str,
    ) -> Result<Option<QuickPayTransactionRow>>;

    /// Claims up to `limit` bound checkouts older than `min_age_seconds` for reconciliation.
    /// Rows that fail to parse are logged and skipped.
    async fn get_quickpay_pending_checkouts(
        &self,
        limit: i32,
        min_age_seconds: i32,
    ) -> Result<Vec<QuickPayTransactionRow>>;

    /// Marks the transaction paid. `affected_rows` is 0 when it was already settled.
    async fn complete_quickpay_transaction(
        &self,
        transaction_id: Uuid,
        checkout_id: &str,
    ) -> Result<QuickPayCompleteResult>;

    async fn expire_quickpay_transaction(
        &self,
        transaction_id: Uuid,
        checkout_id: &str,
    ) -> Result<i32>;

    /// Records a webhook event id. Returns `true` when the event was already processed.
    async fn record_quickpay_webhook_event(
        &self,
        event_id: &str,
        event_type: &str,
        checkout_id: Option<&str>,
        transaction_id: Option<Uuid>,
        outcome: &str,
    ) -> Result<bool>;

    async fn set_quickpay_webhook_event_outcome(
        &self,
        event_id: &str,
        outcome: &str,
        transaction_id: Option<Uuid>,
    ) -> Result<i32>;
}

#[async_trait::async_trait]
impl WebQuickPayTrait for WebDB {
    async fn attach_quickpay_checkout(
        &self,
        transaction_id: Uuid,
        checkout_id: &str,
        live_mode: bool,
    ) -> Result<i32> {
        let mut client = self
            .pool
            .get()
            .await
            .context("Failed to get DB connection")?;

        let query = "EXEC dbo.sp_QuickPayAttachCheckout @TransactionID = @P1, @CheckoutID = @P2, @LiveMode = @P3";
        let row = client
            .query(query, &[&transaction_id, &checkout_id, &live_mode])
            .await
            .context("Query execution failed")?
            .into_row()
            .await
            .context("Failed to fetch row")?;

        parse_affected_rows(row, "sp_QuickPayAttachCheckout")
    }

    async fn get_quickpay_transaction(
        &self,
        transaction_id: Uuid,
    ) -> Result<Option<QuickPayTransactionRow>> {
        let mut client = self
            .pool
            .get()
            .await
            .context("Failed to get DB connection")?;

        let query = "EXEC dbo.sp_QuickPayGetTransaction @TransactionID = @P1";
        let row = client
            .query(query, &[&transaction_id])
            .await
            .context("Query execution failed")?
            .into_row()
            .await
            .context("Failed to fetch row")?;

        row.as_ref().map(parse_quickpay_row).transpose()
    }

    async fn get_quickpay_transaction_by_checkout(
        &self,
        checkout_id: &str,
    ) -> Result<Option<QuickPayTransactionRow>> {
        let mut client = self
            .pool
            .get()
            .await
            .context("Failed to get DB connection")?;

        let query = "EXEC dbo.sp_QuickPayGetTransactionByCheckout @CheckoutID = @P1";
        let row = client
            .query(query, &[&checkout_id])
            .await
            .context("Query execution failed")?
            .into_row()
            .await
            .context("Failed to fetch row")?;

        row.as_ref().map(parse_quickpay_row).transpose()
    }

    async fn get_quickpay_pending_checkouts(
        &self,
        limit: i32,
        min_age_seconds: i32,
    ) -> Result<Vec<QuickPayTransactionRow>> {
        let mut client = self
            .pool
            .get()
            .await
            .context("Failed to get DB connection")?;

        let query = "EXEC dbo.sp_QuickPayGetPendingCheckouts @Limit = @P1, @MinAgeSeconds = @P2";
        let rows = client
            .query(query, &[&limit, &min_age_seconds])
            .await
            .context("Query execution failed")?
            .into_first_result()
            .await
            .context("Failed to fetch results")?;

        let results = rows
            .iter()
            .filter_map(|row| match parse_quickpay_row(row) {
                Ok(parsed) => Some(parsed),
                Err(err) => {
                    error!("Skipping unreadable QuickPay pending checkout row: {err:#}");
                    None
                }
            })
            .collect();

        Ok(results)
    }

    async fn complete_quickpay_transaction(
        &self,
        transaction_id: Uuid,
        checkout_id: &str,
    ) -> Result<QuickPayCompleteResult> {
        let mut client = self
            .pool
            .get()
            .await
            .context("Failed to get DB connection")?;

        let query =
            "EXEC dbo.sp_QuickPayCompleteTransaction @TransactionID = @P1, @CheckoutID = @P2";
        let row = client
            .query(query, &[&transaction_id, &checkout_id])
            .await
            .context("Query execution failed")?
            .into_row()
            .await
            .context("Failed to fetch row")?
            .ok_or_else(|| anyhow!("sp_QuickPayCompleteTransaction returned no row"))?;

        Ok(QuickPayCompleteResult {
            user_num: row
                .try_get::<i64, _>("UserNum")
                .context("Failed to read UserNum")?,
            affected_rows: row
                .try_get::<i32, _>("AffectedRows")
                .context("Failed to read AffectedRows")?
                .ok_or_else(|| anyhow!("AffectedRows is NULL"))?,
        })
    }

    async fn expire_quickpay_transaction(
        &self,
        transaction_id: Uuid,
        checkout_id: &str,
    ) -> Result<i32> {
        let mut client = self
            .pool
            .get()
            .await
            .context("Failed to get DB connection")?;

        let query = "EXEC dbo.sp_QuickPayExpireTransaction @TransactionID = @P1, @CheckoutID = @P2";
        let row = client
            .query(query, &[&transaction_id, &checkout_id])
            .await
            .context("Query execution failed")?
            .into_row()
            .await
            .context("Failed to fetch row")?;

        parse_affected_rows(row, "sp_QuickPayExpireTransaction")
    }

    async fn record_quickpay_webhook_event(
        &self,
        event_id: &str,
        event_type: &str,
        checkout_id: Option<&str>,
        transaction_id: Option<Uuid>,
        outcome: &str,
    ) -> Result<bool> {
        let mut client = self
            .pool
            .get()
            .await
            .context("Failed to get DB connection")?;

        let query = "EXEC dbo.sp_QuickPayRecordWebhookEvent @EventID = @P1, @EventType = @P2, @CheckoutID = @P3, @TransactionID = @P4, @Outcome = @P5";
        let row = client
            .query(
                query,
                &[
                    &event_id,
                    &event_type,
                    &checkout_id,
                    &transaction_id,
                    &outcome,
                ],
            )
            .await
            .context("Query execution failed")?
            .into_row()
            .await
            .context("Failed to fetch row")?
            .ok_or_else(|| anyhow!("sp_QuickPayRecordWebhookEvent returned no row"))?;

        row.try_get::<bool, _>("Duplicate")
            .context("Failed to read Duplicate")?
            .ok_or_else(|| anyhow!("Duplicate is NULL"))
    }

    async fn set_quickpay_webhook_event_outcome(
        &self,
        event_id: &str,
        outcome: &str,
        transaction_id: Option<Uuid>,
    ) -> Result<i32> {
        let mut client = self
            .pool
            .get()
            .await
            .context("Failed to get DB connection")?;

        let query = "EXEC dbo.sp_QuickPaySetWebhookEventOutcome @EventID = @P1, @Outcome = @P2, @TransactionID = @P3";
        let row = client
            .query(query, &[&event_id, &outcome, &transaction_id])
            .await
            .context("Query execution failed")?
            .into_row()
            .await
            .context("Failed to fetch row")?;

        parse_affected_rows(row, "sp_QuickPaySetWebhookEventOutcome")
    }
}
