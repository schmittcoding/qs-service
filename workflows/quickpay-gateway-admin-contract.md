# QuickPay Gateway Admin Contract

> Generated from `ran-models/src/payments/mod.rs` and `ran-access-point/src/routes/admin/recharge/mod.rs`.
> Do not edit manually — re-run ContractGen to regenerate.

Consumer: gs-tool. Base path: `/admin/v{N}/recharge`. Auth: **Admin JWT** (Bearer token). See `recharge-admin-contract.md` for the unchanged recharge endpoints.

## TypeScript Types

```typescript
// payments/mod.rs → AddRechargeInfo (request body of add-recharge-info and update-recharge-info/{id})
export type AddRechargeInfo = {
  type: number;                  // 1 = GCash, 2 = PayPal, 3 = Wise, 4 = PayMongo, 5 = QuickPay
  amount: number;                // for type 5: whole-peso PHP price, 100..50000
  discount: number | null;
  points: number;
  status: number;                // 1 = active
};

// payments/mod.rs → RechargeInfo
export type RechargeInfo = {
  id: string;                    // UUID
  type: number;
  amount: number;
  discount: number | null;
  points: number;
  status: number;
};

// Type 5 price validation error (400)
export type QuickPayPriceErrorResponse = {
  status: "error";
  message: "QuickPay packages require a whole-peso PHP price from 100 to 50000";
};

// Shared payment type labels (WebTransaction.transaction_type and RechargeInfo.type)
export type PaymentType = 1 | 2 | 3 | 4 | 5;
export const PAYMENT_TYPE_LABELS: Record<PaymentType, string> = {
  1: "GCash",
  2: "PayPal",
  3: "Wise",
  4: "PayMongo",
  5: "QuickPay",
};
```

## Payment type labels

| Value | Label | Notes |
|---|---|---|
| 1 | GCash | manual, proof image + reference |
| 2 | PayPal | hosted approval |
| 3 | Wise | manual, reference |
| 4 | PayMongo | hosted checkout |
| 5 | QuickPay | hosted checkout (PHP, whole pesos) |

Used by `transaction_type` on transaction rows, `type` on recharge packages, `method[]` on `GET /recharge` and `category` on `GET /recharge/get-recharge-info`.

---

### POST /admin/v{N}/recharge/add-recharge-info

- **Auth**: Admin JWT
- **Request body**: `AddRechargeInfo`
- **Type 5 rule**: when `type == 5`, `amount` must be a whole-peso PHP price with 100 <= amount <= 50000. The check runs before any database call; other types are unchanged.
- **Response 200**: `{ message: "Added new recharge info successfully" }`
- **Response 400** (type 5, invalid price):
```typescript
// QuickPayPriceErrorResponse
// { "status": "error", "message": "QuickPay packages require a whole-peso PHP price from 100 to 50000" }
```

---

### PUT /admin/v{N}/recharge/update-recharge-info/{id}

- **Auth**: Admin JWT
- **Path param**: `id` — recharge info UUID
- **Request body**: `AddRechargeInfo`
- **Type 5 rule**: same as above, applied to the submitted `type` and `amount`.
- **Response 200**: `RechargeInfo`
- **Response 400** (type 5, invalid price): `QuickPayPriceErrorResponse` (same exact body as above)

---

### GET /admin/v{N}/recharge

- `method[]` accepts `5` (e.g. `?method[]=5`), alone or combined with other values (`?method[]=4&method[]=5`). No contract change; rows with `transaction_type = 5` are returned in `WebTransactionResponse[]`.

### GET /admin/v{N}/recharge/get-recharge-info

- `category=5` returns the type-5 packages. No contract change.

---

## Notes

- A type-5 package is shown to players only when QuickPay is configured on the server and the package is active; whether it is shown to non-admins is a server setting (admin-only mode), not part of this API.
- Admins can approve or decline a pending type-5 transaction via `PUT /admin/v{N}/recharge/update-transaction/{id}` as for any type (status 0 only). A QuickPay checkout that is later confirmed paid is still credited by the server after verification.
