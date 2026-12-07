# QuickPay Gateway Contract (player)

> Generated from `ran-models/src/payments/mod.rs`, `ran-models/src/payments/quickpay/mod.rs`,
> `ran-access-point/src/routes/payments/mod.rs` and `ran-access-point/src/routes/payments/quickpay.rs`.
> Do not edit manually — re-run ContractGen to regenerate.

QuickPay is payment type `5` (hosted checkout, PHP). Consumer: gs-web-2 (server actions only; the browser never calls qs-service directly).
Player base path: `/api/v1`. Auth for player routes is the cookie session (`YXGames`).

## TypeScript Types

```typescript
// payments/mod.rs → RechargeInfo (type 5 rows use the same shape)
export type RechargeInfo = {
  id: string;              // UUID
  type: number;            // 1 = GCash, 2 = PayPal, 3 = Wise, 4 = PayMongo, 5 = QuickPay
  amount: number;          // PHP price; whole pesos 100..50000 for type 5
  discount: number | null;
  points: number;
  status: number;          // 1 = active (only active packages are listed)
};

// payments/quickpay/mod.rs → QuickPayCheckoutResponse (200 body of POST /payments/transaction/{id} for type 5)
export type QuickPayCheckoutResponse = {
  message: string;               // "QuickPay checkout created"
  checkout_session_id: string;   // "cs_..."
  status: string;                // "open"
  approval_url: string;          // redirect target, see "Redirect URL pin"
  recharge_info: RechargeInfo;
  transaction_id: string;        // UUID
  expires_at: string | null;     // ISO 8601, passed through from QuickPay
};

// routes/payments/quickpay.rs → quickpay_error (all QuickPay-specific error bodies)
export type QuickPayErrorCode =
  | "quickpay_not_configured"
  | "checkout_unavailable"
  | "checkout_rejected"
  | "checkout_bind_failed"
  | "invalid_package_price";

export type QuickPayErrorResponse = {
  status: "error";
  error_code: QuickPayErrorCode;
  message: string;
};

// Plain message bodies used by the existing payment routes
export type MessageResponse = { message: string };
export type ErrorResponse = { error: string };

// payments/quickpay/mod.rs → QuickPayWebhookAck (service-to-service only)
export type QuickPayWebhookAck = {
  received: boolean;
  duplicate?: boolean;   // omitted unless true
};
```

## Redirect URL pin (web MUST enforce)

Before redirecting the browser to `approval_url`, gs-web-2 must verify all of:

- origin is exactly `https://quickpayph.com` (scheme `https`, host `quickpayph.com`, no port)
- path matches `^/c/cs_[A-Za-z0-9]+$`
- no query string, no hash, no userinfo (username/password)

Anything else: do not redirect; show a generic "payment unavailable" error. The API already pins the URL to `https://quickpayph.com/c/<checkout id>` and refuses unbound checkouts, but the web must not trust the string blindly.

## Visibility rules for type 5 (admin-only 404 semantics)

A type-5 package is visible to a caller only when QuickPay is configured on the server, the package is active (`status == 1`) and either QuickPay is not in admin-only mode or the session user has role `admin`.

- A hidden type-5 package is indistinguishable from an unknown id: `404 {"message":"Recharge ID not found"}`.
- When QuickPay is not configured, type-5 rows are hidden for everyone on the catalogue and on `GET /{id}`.
- The catalogue endpoints never return 401. Anonymous means no cookie, an unreadable/invalid cookie, or the web's `YXGames=undefined`; the caller is then treated as a non-admin.
- Do not hardcode type 5 availability in the web; render what `GET /get-recharge-info` returns.

## Endpoints

| Method | Path | Auth | Notes |
|---|---|---|---|
| GET | `/api/v1/payments/get-recharge-info` | public, optional session | type 5 included per visibility rules |
| GET | `/api/v1/payments/get-recharge-info/{id}` | public, optional session | 404 for unknown / DB error / hidden type 5 |
| POST | `/api/v1/payments/transaction/{id}` | user session, verified email | type 5 takes no body; not rate limited |
| POST | `/api/v1/payments/webhook/quickpay` | none (HMAC signature) | service-to-service, not for browsers |

---

### GET /api/v1/payments/get-recharge-info

- **Auth**: None required; the session is optional and only read to decide admin visibility of type 5. Never 401.
- **Request body**: —
- **Response 200**: `RechargeInfo[]` (active packages; types 1-4 unchanged; type-5 rows only when visible, see above)
- **Response 500**: `{ "error": "Failed to fetch recharge info" }` (`ErrorResponse`)

---

### GET /api/v1/payments/get-recharge-info/{id}

- **Auth**: None required; optional session (admin visibility of type 5).
- **Path param**: `id` — recharge UUID
- **Response 200**: `RechargeInfo`
- **Response 400**: nil UUID → `{ "error": "Invalid recharge ID format" }` (`ErrorResponse`)
- **Response 404**: `{ "message": "Recharge ID not found" }` (`MessageResponse`) for an unknown id, a database error, or a hidden/inactive type-5 package (all byte-identical).
- **Behaviour change**: unknown id and DB error used to return `500 { "error": "Failed to fetch recharge info" }`; they now return 404. 500 is no longer returned by this route.

---

### POST /api/v1/payments/transaction/{id}

Starts a payment for a recharge package. Type 5 (QuickPay) creates a hosted checkout and returns its URL.

- **Auth**: User session (cookie) and verified email.
- **Path param**: `id` — recharge UUID (type is determined by the package)
- **Request body**: none for type 5 (types 1 and 3 still require `TransactionPayload`, types 2 and 4 no body). A validly tagged gcash/wise body sent with a type-5 package gives `404 {"message":"Recharge ID not found"}` (byte-identical to an unknown id) when the package is not visible to the caller (QuickPay not configured, package inactive, or QuickPay admin-only and caller not admin). Only when the package is visible to the caller does the body give `400 { "message": "Invalid transaction data", "recharge_info": RechargeInfo }`. An unparseable body is treated as no body.
- **Response 200 (type 5)**: `QuickPayCheckoutResponse`. Redirect the browser to `approval_url` (after the URL pin check).

Type-5 check order (applies to requests without a body; all before any transaction row is created): hidden-for-player 404, not configured 503, inactive 404, invalid price 400.

Errors (non-QuickPay-specific ones unchanged):

| Status | Body | When |
|---|---|---|
| 400 | `{"status":"error","error_code":"invalid_package_price","message":"QuickPay packages require a whole-peso PHP price from 100 to 50000"}` | package price is not a whole peso in 100..50000 |
| 400 | `{"message":"Invalid transaction data","recharge_info":RechargeInfo}` | validly tagged body sent for a type-5 package that is visible to the caller |
| 403 | `{"message":"Email verification required to use this feature","error_code":"EMAIL_NOT_VERIFIED"}` | unverified user |
| 404 | `{"message":"Recharge ID not found"}` | unknown id; hidden type 5 (admin-only and caller not admin, or QuickPay not configured and caller not admin); inactive type 5; a body sent for a type-5 package the caller cannot see |
| 422 | `{"message":"Transaction processed without data","recharge_info":RechargeInfo}` | transaction row could not be created |
| 500 | `{"message":"No session found"}` | no / invalid session (existing behaviour, not 401) |
| 500 | `{"status":"error","error_code":"checkout_bind_failed","message":"Could not start the QuickPay checkout. Please try again."}` | checkout could not be bound to the transaction; no URL is returned |
| 502 | `{"status":"error","error_code":"checkout_rejected","message":"QuickPay could not start this checkout. Please try another payment method."}` | QuickPay rejected the request (4xx) |
| 503 | `{"status":"error","error_code":"quickpay_not_configured","message":"QuickPay is not configured"}` | QuickPay not configured (only reachable by an admin session without a body; a player gets the hidden-package 404) |
| 503 | `{"status":"error","error_code":"checkout_unavailable","message":"QuickPay is temporarily unavailable. Please try again in a few minutes."}` | timeout / 5xx / ambiguous provider result; safe to retry later |

Types of the bodies: `QuickPayErrorResponse` for rows with `error_code`, `MessageResponse` for the others (the 400/422 "Invalid transaction data" and "Transaction processed without data" bodies also carry `recharge_info: RechargeInfo`).

Web handling guidance: branch on `status` first, then `error_code`. Never show provider details; show the `message` or a generic text.

---

### POST /api/v1/payments/webhook/quickpay (service-to-service, NOT for browsers)

Called by QuickPay only. Authenticated by the `QuickPay-Signature` HMAC header; no cookie, no JWT. The web must never call this route and does not need to model it beyond the ack.

- **Request body**: raw signed JSON (max 256 KiB)
- **Responses**: `200 QuickPayWebhookAck` (also for ignored events and duplicates), `400 invalid_payment_event`, `401 invalid_payment_signature`, `413` (body too large), `429` (rate limit), `500`/`503` `processing_failed` or `quickpay_not_configured` (QuickPay retries).
- Credits are applied server-side only after the checkout is re-verified with QuickPay.

---

## Notes

- Points are credited server-side after QuickPay confirms payment; the web should treat the redirect back from QuickPay as informational and re-read the profile/points rather than assuming a credit.
- `transaction_id` in `QuickPayCheckoutResponse` identifies the pending transaction (status 0) shown in recharge logs.
