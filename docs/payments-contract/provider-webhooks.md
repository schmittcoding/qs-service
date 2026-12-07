# Provider webhooks

This contract documents the current Rust implementation as of **2026-10-16**. The endpoints are server-to-server, under **`{api_origin}/api/v1/payments/webhook/*`**. The machine-readable fragment is [parts/webhooks.openapi.json](parts/webhooks.openapi.json); `RechargeInfo` and the status codes are shared with [parts/payments.openapi.json](parts/payments.openapi.json). The examples are synthetic.

Implementation sources:
- [PayPal handler](../../ran-access-point/src/routes/payments/mod.rs#L716)
- [PayMongo handler](../../ran-access-point/src/routes/payments/mod.rs#L875)
- [Invoice-ID extraction](../../ran-access-point/src/routes/payments/mod.rs#L1116)
- [Status mapping](../../ran-access-point/src/routes/payments/mod.rs#L1142)
- [PayMongo webhook structs](../../ran-access-point/src/routes/payments/paymongo_integration.rs#L205)
- [Status update](../../ran-db-core/src/webmanager/transaction/mod.rs#L91)
- [Points trigger](../../db-scripts/webdb/Triggers/trg_AddWebPoints.sql)
- [QuickPay webhook handler](../../ran-access-point/src/routes/payments/quickpay.rs)
- [QuickPay signature and envelope checks](../../ran-access-point/src/services/quickpay/verify.rs)
- [QuickPay settlement](../../ran-access-point/src/services/quickpay/settle.rs)
- [QuickPay reconcile job](../../ran-access-point/src/services/quickpay/reconcile.rs)
- [QuickPay DB trait](../../ran-db-core/src/webmanager/quickpay/mod.rs) and the `sp_QuickPay*` procedures in [db-scripts/webdb/Procedures/Payments](../../db-scripts/webdb/Procedures/Payments)

## Endpoint inventory

| Method and path | Caller | Body | Success |
| --- | --- | --- | --- |
| `POST /api/v1/payments/webhook/paypal` | PayPal | PayPal event JSON | 200 `{"message": ...}` |
| `POST /api/v1/payments/webhook/paymongo` | PayMongo | PayMongo event JSON | 200 `text/plain` `Webhook received and processed` |
| `POST /api/v1/payments/webhook/quickpay` | QuickPay PH | Raw signed QuickPay event JSON (header `QuickPay-Signature`) | 200 `{"received":true}` (or `{"received":true,"duplicate":true}`) |

## Responsibility boundary

The PayPal and PayMongo webhooks are the only way a PayPal (type 2) or PayMongo (type 4) transaction leaves **Pending**. Each one does exactly this:

1. Resolve the gs-api `transaction_id` that was embedded at checkout.
2. Run `UPDATE WebTransaction SET TransactionStatus = @new WHERE TransactionID = @id AND TransactionStatus = 0`.

A QuickPay (type 5) transaction leaves **Pending** through the QuickPay webhook **or** the 30-second reconcile job (or, as for every type, an administrator's manual status update). The webhook and the job share one path: find the row by its bound `ProviderCheckoutID`, re-read the checkout from QuickPay, verify it, then run a guarded update. Credit is `TransactionStatus IN (0, 2) → 1` and expiry is `0 → 2`, each also requiring `TransactionType = 5` and the matching `ProviderCheckoutID`.

Crediting is done by the database trigger, not by Rust. `trg_AddWebPoints` adds `TransactionAmount` (the package points) to `WebUser.WebPoints` for each row that changes from non-1 to 1. Because a row that is already Approved (1) can never match these updates, a transaction is credited at most once, even if a provider delivers the same event several times or the webhook and the job race.

| Correlation key | Set by `POST /transaction/{id}` as | Read back from |
| --- | --- | --- |
| PayPal | `purchase_units[0].invoice_id = transaction_id` | `resource.invoice_id`, then `resource.purchase_units[0].invoice_id`, then `resource.custom` |
| PayMongo | checkout `metadata.transaction_id = transaction_id` (and `reference_number`) | `data.attributes.data.attributes.metadata.transaction_id` |
| QuickPay | checkout `reference = metadata.transaction_id = transaction_id`; the returned checkout id is bound as `WebTransaction.ProviderCheckoutID` | Checkout id at `data.id` (`checkout.paid` / `checkout.expired`) or `data.checkout.id` (`checkout.extra_payment`), looked up by `ProviderCheckoutID` |

## Authentication

**PayPal and PayMongo: there is none.** PayPal signature verification is absent (the HMAC helper is commented out). The PayMongo `PayMongo-Signature` check exists in `paymongo_integration.rs`, but its call is commented out. Anyone who can reach these URLs and knows a Pending transaction UUID can approve that transaction. If you replicate these endpoints, add provider signature verification. This document describes the endpoints as they are.

**QuickPay: signed.** Every request must carry a valid `QuickPay-Signature` HMAC (see [QuickPay → Signature](#signature)), and even a validly signed event only triggers a re-read of the checkout from QuickPay; nothing is credited from the event body.

## PayPal

`POST /api/v1/payments/webhook/paypal`, with `Content-Type: application/json`.

Only these fields are read:

```text
{ event_type, resource: { id, invoice_id?, purchase_units?: [{ invoice_id? }], custom? } }
```

```json
{
  "id": "WH-58D329510W468432D-8HN650336L201105X",
  "event_type": "PAYMENT.CAPTURE.COMPLETED",
  "resource": {"id": "2GG279541U471931P", "invoice_id": "9f1c2d3e-4b5a-4c6d-8e7f-a0b1c2d3e4f5", "status": "COMPLETED"}
}
```

The handler first validates that `resource`, `resource.id` (a string) and `event_type` are present. It then dispatches on `event_type`:

| `event_type` | Action | New status | Response |
| --- | --- | --- | --- |
| `CHECKOUT.ORDER.APPROVED` | Capture the order through the PayPal API using `resource.id`. If the invoice ID resolves, invalidate the buyer's profile cache. | Unchanged | 200 `Capture successful` / 500 `Failed to capture order` |
| `PAYMENT.CAPTURE.COMPLETED` | Update the transaction and invalidate the buyer's profile cache | `1` | 200 `Webhook processed successfully` / 500 `Failed to process transaction` |
| `CHECKOUT.CAPTURE.COMPLETED` | Same branch as above, but the status mapping yields `0` | `0` (no effect) | Same as above |
| `PAYMENT.CAPTURE.DENIED`, `PAYMENT.CAPTURE.DECLINED` | Update the transaction. A failed update is only logged. | `2` | 200 `Payment declined webhook received` |
| anything else (or a non-string `event_type`) | None | — | 200 `Webhook received, but not processed` |

The normal PayPal sequence is: buyer approves → `CHECKOUT.ORDER.APPROVED` (server captures) → `PAYMENT.CAPTURE.COMPLETED` (status 1, points credited).

| HTTP | Body | Condition |
| --- | --- | --- |
| 400 | `{"message":"Missing resources in webhook payload"}` | No `resource` |
| 400 | `{"message":"Missing order_id in webhook payload"}` | `resource.id` missing or not a string |
| 400 | `{"message":"Missing event_type in webhook payload"}` | No `event_type` |
| 400 | `{"message":"Missing custom_id in webhook payload"}` | COMPLETED event without a resolvable invoice ID |
| 400 | `{"message":"Invalid transaction UUID"}` | The invoice ID is not a UUID (COMPLETED or DENIED/DECLINED) |
| 400 / 415 | plain text | Malformed JSON / wrong content type (actix extractor) |
| 500 | `{"message":"Failed to process transaction"}` | COMPLETED update failed: unknown ID, the row is **no longer Pending** (e.g. a redelivery), or a DB error. PayPal retries non-2xx deliveries. |
| 500 | `{"message":"Failed to capture order"}` | PayPal capture API failure |

## PayMongo

`POST /api/v1/payments/webhook/paymongo`. The body is read as raw bytes, decoded as UTF-8, and parsed as `PayMongoWebhookPayload`:

```json
{
  "data": {
    "id": "evt_example123",
    "type": "event",
    "attributes": {
      "type": "payment.paid",
      "livemode": false,
      "data": {
        "id": "pay_example456",
        "type": "payment",
        "attributes": {"amount": 49900, "currency": "PHP", "status": "paid", "metadata": {"transaction_id": "9f1c2d3e-4b5a-4c6d-8e7f-a0b1c2d3e4f5"}}
      },
      "created_at": 1792130000,
      "updated_at": 1792130000
    }
  }
}
```

| Field path | Required / nullable | Interpretation |
| --- | --- | --- |
| `data.id`, `data.type` | Required strings | Event ID / `"event"`. Not used. |
| `data.attributes.type` | Required string | The event name. Only `payment.paid` and `payment.failed` are handled. |
| `data.attributes.livemode` | Required bool | Not checked: test-mode events also settle transactions |
| `data.attributes.created_at`, `updated_at` | Required u64 | Unix seconds. Not used. |
| `data.attributes.data.id`, `.type` | Required strings | Payment ID / `"payment"`. Not used. |
| `data.attributes.data.attributes` | Required object | Re-parsed only for handled events. It must contain a `metadata` key, which may be `null`. |
| `...attributes.metadata.transaction_id` | Optional UUID string | The gs-api transaction to settle |

| Event | New status |
| --- | --- |
| `payment.paid` | `1` (points credited by the trigger) |
| `payment.failed` | `2` |
| any other | ignored |

Responses:

| HTTP | Body | Condition |
| --- | --- | --- |
| 200 | text `Webhook received and processed` | **Always** once the payload parses. This includes unknown events, a missing `transaction_id`, and failed or duplicate status updates, so PayMongo never retries those. |
| 400 | text `Invalid UTF-8 payload` | Body is not UTF-8 |
| 400 | text `Invalid payload format` | Body does not match `PayMongoWebhookPayload` |
| 400 | text `Error processing payment.paid event` / `...payment.failed event` | The inner attributes have no `metadata` key |
| 400 | JSON `{"message":"Invalid transaction UUID "}` (trailing space) | `metadata.transaction_id` is not a UUID |

Unlike PayPal, this handler does **not** invalidate the buyer's profile cache. The player's displayed `web_points` can stay stale until the cache entry is refreshed or the player signs in again.

## QuickPay

`POST /api/v1/payments/webhook/quickpay`. QuickPay PH calls it for hosted checkouts created by `POST /transaction/{id}` on a type-5 package. The body is read as raw bytes (`web::Bytes`), and the `Content-Type` header is not checked.

| Item | Contract |
| --- | --- |
| Mounting | Own scope `web::scope("/webhook/quickpay")` inside `payments::configure`, handler `#[post("")]`. Registered before `/transaction`; it does not shadow `/webhook/paypal` or `/webhook/paymongo`. |
| Body limit | 256 KiB (`web::PayloadConfig::new(262_144)` on this scope only). Larger → **413** (actix plain text). |
| Rate limit | `webhook_rate_limiter()`: per client IP (`X-Forwarded-For`, then `X-Real-IP`, then the peer address), per worker; burst 60, then 1 request per second. Over the quota → **429** `{"message":"Too many requests. Please try again later."}`. |
| Configuration | `QUICKPAY_*` env vars, loaded once at startup (see [`ran-access-point/payments.env.example`](../../ran-access-point/payments.env.example)). Missing or invalid configuration disables QuickPay; the webhook then returns **503**. |
| Logging | Request headers and the body are never logged. Payer data is never stored. Logs and alerts carry ids only. |

### Correlation key

| Value | Where it is set | How it is used |
| --- | --- | --- |
| `transaction_id` (WebTransaction.TransactionID) | `POST /transaction/{id}` sends it as the checkout `reference` **and** `metadata.transaction_id`; `metadata.recharge_id` carries the package id | `reference = metadata.transaction_id = transaction_id`. Checked again when the checkout is verified. |
| Checkout id (`cs_…`) | Returned by QuickPay at creation, then bound to the row with `sp_QuickPayAttachCheckout` (`WebTransaction.ProviderCheckoutID`, unique, plus `ProviderLiveMode`) **before** the checkout URL is returned to the browser | The webhook finds the transaction **by `ProviderCheckoutID`**, never by metadata alone. |
| `metadata.transaction_id` from the event | QuickPay echoes the metadata | Used only when no row has the checkout id, to tell `unbound_checkout` (the row exists but has no checkout bound) from `unknown_checkout`. Both raise a Discord alert; gs-api never binds a checkout from a webhook. |

The creation request also carries `Idempotency-Key: qs-checkout-{transaction_id}`, so a retried create for the same transaction cannot make a second checkout.

### Signature

Header: `QuickPay-Signature: t=<unix>,v1=<hex>`. The check runs on the raw body **before any JSON parsing**:

1. Exactly one `QuickPay-Signature` header, at most 1024 bytes, valid UTF-8. Zero or several headers fail.
2. Split on `,`, then on the first `=`. Only `t` and `v1` are allowed, each exactly once, in either order.
3. `t` is 1–12 ASCII digits, and `|server now − t| ≤ 300` seconds.
4. `v1` is exactly 64 lowercase hex characters (`[0-9a-f]`).
5. Expected = `HMAC-SHA256(key = the whole QUICKPAY_WEBHOOK_SECRET string, including its "whsec_" prefix, as UTF-8 bytes, message = t exactly as received + "." + raw body bytes)`. It is compared with `v1` in constant time.

Any failure → **401** `{"status":"error","error_code":"invalid_payment_signature","message":"Invalid signature"}`. Keying with the secret stripped of `whsec_` does **not** verify.

### Events

The envelope is `{ id, type, livemode?, test?, data }`. Unknown fields are ignored. `id` must be `evt_` followed by 1–64 ASCII alphanumerics.

| `type` | Checkout id | Transaction id (diagnostics only) | Action |
| --- | --- | --- | --- |
| `checkout.paid` | `data.id` (`data` **is** the checkout object, `"object":"checkout"`) | `data.metadata.transaction_id` | Re-read the checkout, verify it, then credit (see below) |
| `checkout.expired` | `data.id` | `data.metadata.transaction_id` | Re-read the checkout. If QuickPay reports `expired` and the row is Pending, set status `2` with `AdminRemarks = 'QuickPay checkout expired'` |
| `checkout.extra_payment` | `data.checkout.id` | `data.checkout.metadata.transaction_id` | No status change. Discord alert with the checkout id and `data.payment.id` (a JSON **integer**): refund by hand in the QuickPay dashboard |
| `"test": true` (any type), `withdrawal.*`, `payout_account.*`, any unknown type | — | — | Acknowledge with 200 and record outcome `ignored` (best effort) |

Order of checks: the event id is validated first. Ignorable events are then acknowledged **before** the `livemode` check, because events such as `payout_account.changed` are always live. For the three `checkout.*` types, `livemode` must be present and equal the server mode (`QUICKPAY_MODE=live` ⇔ `true`), `data` must be an object, and the checkout id must be `cs_` followed by 1–64 ASCII alphanumerics. Otherwise → **400** `invalid_payment_event`.

Settlement is decided by the status of the **re-read** checkout, not by the event type. For example, a `checkout.expired` event for a checkout that QuickPay now reports as `paid` credits the row.

### Idempotency

`sp_QuickPayRecordWebhookEvent` claims the event id in `QuickPayWebhookEvent` (primary key `EventID`, outcome `processing`) before any processing:

- Already claimed → **200** `{"received":true,"duplicate":true}`, with no processing.
- Stored outcome `failed` → the event is claimed again and processed, so QuickPay's retry is not swallowed as a duplicate.
- After processing, `sp_QuickPaySetWebhookEventOutcome` stores the outcome: `credited`, `already_credited`, `left_open`, `expired`, `mismatch`, `extra_payment`, `unknown_checkout`, `unbound_checkout`, `ignored` or `failed`.

If the process dies mid-processing, the event stays at `processing`, and retries are answered as duplicates. The reconcile job still settles the bound checkout, so only the audit outcome is stale.

### Verify before credit

The event body is never trusted for status or amount. For `checkout.paid` and `checkout.expired`, gs-api looks up the row by `ProviderCheckoutID` and calls `GET https://quickpayph.com/api/v1/checkouts/{id}` with the secret key. It credits only when **all** of these hold for the re-read checkout:

| Check | Expected |
| --- | --- |
| `status` | `paid` |
| `amount` | `TransactionPrice × 100` centavos (whole pesos, ₱100–₱50,000) |
| `currency` | `PHP` |
| `livemode` | The server mode, **and** the `ProviderLiveMode` stored when the checkout was bound |
| `metadata.transaction_id` and `reference` | The row's `TransactionID` |
| `id` | The row's `ProviderCheckoutID` |

| Re-read status | Checks | Row status | Result (outcome) |
| --- | --- | --- | --- |
| `paid` | pass | 0 or 2 | `sp_QuickPayCompleteTransaction`: status → `1` (`credited`). The trigger adds the points; gs-api then invalidates the buyer's profile cache and recharge-log cache and sends a Discord notice. |
| `paid` | pass | 1 | Nothing (`already_credited`). Losing a concurrent race ends here too. |
| `paid` | fail | any | No credit; logged and Discord alert (`mismatch`) |
| `expired` | — | 0 | `sp_QuickPayExpireTransaction`: status → `2` (`expired`) |
| `open` | — | any | Nothing (`left_open`) |
| anything else | — | any | Nothing (`ignored`) |

A paid checkout on a row that was declined (status 2, by expiry or by an administrator) is still credited after verification, because the money was received.

### Responses

| HTTP | Body | Condition | QuickPay retries |
| --- | --- | --- | --- |
| 200 | `{"received":true}` | Processed (any verified outcome above), or ignored | No |
| 200 | `{"received":true,"duplicate":true}` | Event id already claimed | No |
| 400 | `{"status":"error","error_code":"invalid_payment_event","message":"Invalid event"}` | Signature valid, envelope unusable | — |
| 401 | `{"status":"error","error_code":"invalid_payment_signature","message":"Invalid signature"}` | Signature check failed | — |
| 413 | plain text | Body over 256 KiB | — |
| 429 | `{"message":"Too many requests. Please try again later."}` | Rate limit | Yes |
| 500 | `{"status":"error","error_code":"processing_failed","message":"Processing failed"}` | DB error while claiming or settling, or a non-outage provider error (outcome set to `failed`) | Yes |
| 503 | `{"status":"error","error_code":"quickpay_not_configured","message":"QuickPay is not configured"}` | QuickPay disabled or misconfigured on the server | Yes |
| 503 | `{"status":"error","error_code":"processing_failed","message":"Processing failed"}` | QuickPay unavailable while re-reading the checkout (timeout, transport error, 5xx, 429); outcome set to `failed` | Yes |

Unlike the PayMongo handler, every failure is returned to QuickPay, so it retries (for up to 72 hours).

### Reconcile job

`spawn_quickpay_reconcile` (`services/quickpay/reconcile.rs`) runs only when QuickPay is configured. Every **30 s** it calls `sp_QuickPayGetPendingCheckouts(@Limit = 10, @MinAgeSeconds = 60)`, which returns type-5 rows that:

- have a checkout bound,
- were created between 60 seconds and 7 days ago,
- are Pending, or were expired by QuickPay (`AdminRemarks = 'QuickPay checkout expired'`),
- are ordered by the oldest `ProviderCheckedAt` first (never-checked rows first); each picked row is stamped.

Each row goes through the same verify-before-credit path as the webhook. A provider or DB error is logged with ids only, and the row is retried on a later tick. A mismatch is alerted once per transaction per process (the dedupe set is cleared after 1000 entries). The job covers missed webhooks and local development without a tunnel; at most about 20 checkout reads per minute, well under QuickPay's 120 requests per minute per key.

## Source and verification boundaries

- **How this was derived:** the event names, branches and messages come from reading the handlers.
- **Not tested:** no PayPal or PayMongo sandbox delivery was replayed for this document. The QuickPay section follows the implementation plan and the unit-tested pure functions in `services/quickpay/verify.rs` (signature, envelope, checkout validation); no live QuickPay delivery was replayed for it.
- **QuickPay event shapes:** `checkout.paid` / `checkout.expired` carry the checkout object as `data` (id at `data.id`); only `checkout.extra_payment` nests it under `data.checkout`, with an integer `data.payment.id`.
- **Inferred, not observed:** PayPal's real event payloads also contain many fields this API ignores. The status that PayMongo reports for a newly created checkout session (`active`) is inferred from PayMongo's API, not observed.
