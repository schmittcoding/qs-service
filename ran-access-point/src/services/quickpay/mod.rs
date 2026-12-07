//! QuickPay PH hosted checkout: configuration, HTTP client and type-5 visibility rules.

pub mod reconcile;
pub mod settle;
pub mod verify;

use std::time::Duration;

use anyhow::Context;
use ran_models::payments::quickpay::{
    QuickPayCheckout, QuickPayCreateCheckoutRequest, QuickPayMetadata,
};
use reqwest::{
    header::{HeaderMap, ACCEPT, CONTENT_TYPE},
    redirect::Policy,
    StatusCode,
};
use secrecy::{ExposeSecret, SecretString};
use uuid::Uuid;

use self::verify::CreateOutcome;

pub const BASE_URL: &str = "https://quickpayph.com/api/v1";
pub const INVALID_PRICE_MESSAGE: &str =
    "QuickPay packages require a whole-peso PHP price from 100 to 50000";

/// Cap for successful provider response bodies (256 KiB).
const RESPONSE_LIMIT: usize = 262_144;
/// Cap for provider error bodies; only the allowlisted error code is read from them.
const ERROR_BODY_LIMIT: usize = 4_096;
const WEBHOOK_SECRET_MIN: usize = 16;
const CHECKOUT_EXPIRES_IN_MINUTES: u32 = 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickPayMode {
    Test,
    Live,
}

impl QuickPayMode {
    pub fn is_live(self) -> bool {
        self == QuickPayMode::Live
    }

    fn key_prefix(self) -> &'static str {
        match self {
            QuickPayMode::Test => "qp_test_",
            QuickPayMode::Live => "qp_live_",
        }
    }
}

/// Validated QuickPay settings. `SecretString` keeps both secrets out of `Debug` output.
#[derive(Debug)]
pub struct QuickPayConfig {
    pub mode: QuickPayMode,
    pub secret_key: SecretString,
    pub webhook_secret: SecretString,
    pub success_url: String,
    pub cancel_url: String,
    pub admin_only: bool,
}

/// Configuration failure. The payload is the variable name only, never its value.
#[derive(Debug, PartialEq, Eq)]
pub enum ConfigError {
    Invalid(&'static str),
}

impl QuickPayConfig {
    /// Parses the `QUICKPAY_*` variables through `lookup`.
    ///
    /// Returns `Ok(None)` when QuickPay is disabled, and `Err` naming the first invalid variable.
    pub fn from_vars(lookup: impl Fn(&str) -> Option<String>) -> Result<Option<Self>, ConfigError> {
        match lookup("QUICKPAY_ENABLED").as_deref() {
            None | Some("false") | Some("0") => return Ok(None),
            Some("true") | Some("1") => {}
            Some(_) => return Err(ConfigError::Invalid("QUICKPAY_ENABLED")),
        }

        let mode = match lookup("QUICKPAY_MODE").as_deref() {
            Some("test") => QuickPayMode::Test,
            Some("live") => QuickPayMode::Live,
            _ => return Err(ConfigError::Invalid("QUICKPAY_MODE")),
        };

        let prefix = mode.key_prefix();
        let secret_key = lookup("QUICKPAY_SECRET_KEY")
            .filter(|key| key.starts_with(prefix) && key.len() > prefix.len())
            .ok_or(ConfigError::Invalid("QUICKPAY_SECRET_KEY"))?;

        let webhook_secret = lookup("QUICKPAY_WEBHOOK_SECRET")
            .filter(|secret| secret.starts_with("whsec_") && secret.len() >= WEBHOOK_SECRET_MIN)
            .ok_or(ConfigError::Invalid("QUICKPAY_WEBHOOK_SECRET"))?;

        let success_url = lookup("QUICKPAY_SUCCESS_URL")
            .filter(|url| https_url_valid(url))
            .ok_or(ConfigError::Invalid("QUICKPAY_SUCCESS_URL"))?;

        let cancel_url = lookup("QUICKPAY_CANCEL_URL")
            .filter(|url| https_url_valid(url))
            .ok_or(ConfigError::Invalid("QUICKPAY_CANCEL_URL"))?;

        Ok(Some(Self {
            mode,
            secret_key: SecretString::from(secret_key),
            webhook_secret: SecretString::from(webhook_secret),
            success_url,
            cancel_url,
            admin_only: admin_only_flag(lookup("QUICKPAY_ADMIN_ONLY").as_deref()),
        }))
    }
}

fn https_url_valid(raw: &str) -> bool {
    url::Url::parse(raw).is_ok_and(|url| url.scheme() == "https" && url.host().is_some())
}

/// QuickPay is admin-only unless `QUICKPAY_ADMIN_ONLY` is exactly `0`.
pub fn admin_only_flag(v: Option<&str>) -> bool {
    v != Some("0")
}

/// Loads QuickPay from the process environment once at startup. Never panics.
pub fn load() -> Option<QuickPayClient> {
    match QuickPayConfig::from_vars(|key| std::env::var(key).ok()) {
        Ok(None) => {
            tracing::info!("QuickPay is disabled");
            None
        }
        Err(ConfigError::Invalid(variable)) => {
            tracing::error!(
                variable,
                "invalid QuickPay configuration; QuickPay disabled"
            );
            None
        }
        Ok(Some(config)) => match QuickPayClient::new(config) {
            Ok(client) => {
                tracing::info!(
                    live = client.is_live(),
                    admin_only = client.admin_only(),
                    "QuickPay enabled"
                );
                Some(client)
            }
            Err(err) => {
                tracing::error!("{err:#}; QuickPay disabled");
                None
            }
        },
    }
}

/// Failure of `GET /checkouts/{id}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetrieveError {
    /// Transport error, timeout, 429 or 5xx.
    Unavailable,
    /// Any other non-200 status.
    Rejected(u16),
    /// Body over the cap or not a checkout object.
    InvalidResponse,
    /// The checkout id failed the `cs_` format check; nothing was sent.
    InvalidId,
}

impl RetrieveError {
    pub fn is_outage(self) -> bool {
        self == RetrieveError::Unavailable
    }
}

#[derive(Debug)]
pub struct QuickPayClient {
    config: QuickPayConfig,
    http: reqwest::Client,
}

impl QuickPayClient {
    pub fn new(config: QuickPayConfig) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .build()
            .context("Failed to build QuickPay HTTP client")?;

        Ok(Self { config, http })
    }

    pub fn mode(&self) -> QuickPayMode {
        self.config.mode
    }

    pub fn is_live(&self) -> bool {
        self.config.mode.is_live()
    }

    pub fn admin_only(&self) -> bool {
        self.config.admin_only
    }

    pub fn webhook_secret(&self) -> &SecretString {
        &self.config.webhook_secret
    }

    /// Creates a hosted checkout for `transaction_id`, idempotent per transaction.
    pub async fn create_checkout(
        &self,
        transaction_id: Uuid,
        recharge_id: Uuid,
        centavos: i64,
    ) -> CreateOutcome {
        let request = QuickPayCreateCheckoutRequest {
            amount: centavos,
            currency: "PHP".to_string(),
            reference: transaction_id.to_string(),
            metadata: QuickPayMetadata {
                transaction_id: transaction_id.to_string(),
                recharge_id: recharge_id.to_string(),
            },
            expires_in_minutes: CHECKOUT_EXPIRES_IN_MINUTES,
            success_url: self.config.success_url.clone(),
            cancel_url: self.config.cancel_url.clone(),
        };

        let body = match serde_json::to_vec(&request) {
            Ok(body) => body,
            Err(_) => {
                tracing::error!(%transaction_id, "Failed to serialize QuickPay checkout request");
                return CreateOutcome::Ambiguous;
            }
        };

        let response = match self
            .http
            .post(format!("{BASE_URL}/checkouts"))
            .bearer_auth(self.config.secret_key.expose_secret())
            .header("Idempotency-Key", format!("qs-checkout-{transaction_id}"))
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json")
            .body(body)
            .send()
            .await
        {
            Ok(response) => response,
            Err(err) => {
                tracing::warn!(
                    %transaction_id,
                    timeout = err.is_timeout(),
                    "QuickPay create checkout request failed"
                );
                return verify::classify(None, &HeaderMap::new(), None, &request, self.config.mode);
            }
        };

        let status = response.status();
        let headers = response.headers().clone();
        let limit = if status.is_success() {
            RESPONSE_LIMIT
        } else {
            ERROR_BODY_LIMIT
        };
        let body = read_capped(response, limit).await.ok();
        let status = status.as_u16();

        if status == 401 || status == 403 {
            let code = body
                .as_deref()
                .and_then(verify::error_code)
                .unwrap_or("unknown");
            tracing::warn!(status, code, "QuickPay rejected the API credentials");
        }

        let outcome = verify::classify(
            Some(status),
            &headers,
            body.as_deref(),
            &request,
            self.config.mode,
        );
        if outcome == CreateOutcome::Ambiguous {
            tracing::warn!(%transaction_id, status, "QuickPay create checkout outcome is ambiguous");
        }
        outcome
    }

    /// Fetches the current state of a checkout. Invalid ids are refused before any request.
    pub async fn retrieve_checkout(
        &self,
        checkout_id: &str,
    ) -> Result<QuickPayCheckout, RetrieveError> {
        if !verify::valid_provider_id(checkout_id, "cs_") {
            return Err(RetrieveError::InvalidId);
        }

        let response = self
            .http
            .get(format!("{BASE_URL}/checkouts/{checkout_id}"))
            .bearer_auth(self.config.secret_key.expose_secret())
            .header(ACCEPT, "application/json")
            .send()
            .await
            .map_err(|_| RetrieveError::Unavailable)?;

        let status = response.status();
        if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS {
            return Err(RetrieveError::Unavailable);
        }
        if status != StatusCode::OK {
            let code = read_capped(response, ERROR_BODY_LIMIT)
                .await
                .ok()
                .as_deref()
                .and_then(verify::error_code)
                .unwrap_or("unknown");
            tracing::warn!(
                status = status.as_u16(),
                code,
                "QuickPay rejected the checkout lookup"
            );
            return Err(RetrieveError::Rejected(status.as_u16()));
        }

        let body = read_capped(response, RESPONSE_LIMIT)
            .await
            .map_err(|err| match err {
                ReadError::Transport => RetrieveError::Unavailable,
                ReadError::TooLarge => RetrieveError::InvalidResponse,
            })?;
        serde_json::from_slice(&body).map_err(|_| RetrieveError::InvalidResponse)
    }
}

/// Why `read_capped` returned no body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadError {
    /// The body is larger than the cap.
    TooLarge,
    /// The connection failed or timed out mid-body.
    Transport,
}

/// Reads at most `limit` bytes of `resp`.
async fn read_capped(mut resp: reqwest::Response, limit: usize) -> Result<Vec<u8>, ReadError> {
    if resp.content_length().is_some_and(|n| n > limit as u64) {
        return Err(ReadError::TooLarge);
    }

    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|_| ReadError::Transport)? {
        if chunk.len() > limit.saturating_sub(body.len()) {
            return Err(ReadError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Whether a type-5 recharge package is listed. `admin_only` is `None` when QuickPay is not configured.
pub fn type5_visible(admin_only: Option<bool>, is_admin: bool, status: i16) -> bool {
    match admin_only {
        None => false,
        Some(admin_only) => status == 1 && (!admin_only || is_admin),
    }
}

/// Whether a type-5 purchase is answered with 404. Fails closed: unconfigured counts as admin-only.
pub fn type5_hidden_for_purchase(admin_only: Option<bool>, is_admin: bool) -> bool {
    admin_only.unwrap_or(true) && !is_admin
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn fake_secret_key(prefix: &str) -> String {
        prefix.to_string() + &"x".repeat(24)
    }

    fn fake_webhook_secret() -> String {
        "whsec_".to_string() + &"x".repeat(32)
    }

    fn valid_vars() -> HashMap<&'static str, String> {
        HashMap::from([
            ("QUICKPAY_ENABLED", "true".to_string()),
            ("QUICKPAY_MODE", "test".to_string()),
            ("QUICKPAY_SECRET_KEY", fake_secret_key("qp_test_")),
            ("QUICKPAY_WEBHOOK_SECRET", fake_webhook_secret()),
            (
                "QUICKPAY_SUCCESS_URL",
                "https://example.invalid/dashboard/recharge/success".to_string(),
            ),
            (
                "QUICKPAY_CANCEL_URL",
                "https://example.invalid/dashboard/recharge/cancel".to_string(),
            ),
        ])
    }

    fn parse(vars: &HashMap<&'static str, String>) -> Result<Option<QuickPayConfig>, ConfigError> {
        QuickPayConfig::from_vars(|key| vars.get(key).cloned())
    }

    fn parse_with(key: &'static str, value: &str) -> Result<Option<QuickPayConfig>, ConfigError> {
        let mut vars = valid_vars();
        vars.insert(key, value.to_string());
        parse(&vars)
    }

    #[test]
    fn test_from_vars_valid_set() {
        let config = parse(&valid_vars())
            .expect("should parse")
            .expect("should be enabled");

        assert_eq!(config.mode, QuickPayMode::Test);
        assert!(!config.mode.is_live());
        assert_eq!(
            config.secret_key.expose_secret(),
            fake_secret_key("qp_test_")
        );
        assert_eq!(config.webhook_secret.expose_secret(), fake_webhook_secret());
        assert_eq!(
            config.success_url,
            "https://example.invalid/dashboard/recharge/success"
        );
        assert_eq!(
            config.cancel_url,
            "https://example.invalid/dashboard/recharge/cancel"
        );
        assert!(config.admin_only);
    }

    #[test]
    fn test_from_vars_valid_live_set() {
        let mut vars = valid_vars();
        vars.insert("QUICKPAY_ENABLED", "1".to_string());
        vars.insert("QUICKPAY_MODE", "live".to_string());
        vars.insert("QUICKPAY_SECRET_KEY", fake_secret_key("qp_live_"));

        let config = parse(&vars)
            .expect("should parse")
            .expect("should be enabled");
        assert!(config.mode.is_live());
    }

    #[test]
    fn test_from_vars_disabled_values() {
        let mut vars = valid_vars();
        vars.remove("QUICKPAY_ENABLED");
        assert_eq!(parse(&vars).map(|c| c.is_none()), Ok(true));

        for value in ["false", "0"] {
            assert_eq!(
                parse_with("QUICKPAY_ENABLED", value).map(|c| c.is_none()),
                Ok(true),
                "{value}"
            );
        }
    }

    #[test]
    fn test_from_vars_rejects_invalid_enabled() {
        for value in ["yes", "TRUE", ""] {
            assert_eq!(
                parse_with("QUICKPAY_ENABLED", value).err(),
                Some(ConfigError::Invalid("QUICKPAY_ENABLED")),
                "{value}"
            );
        }
    }

    #[test]
    fn test_from_vars_rejects_invalid_mode() {
        let mut vars = valid_vars();
        vars.remove("QUICKPAY_MODE");
        assert_eq!(
            parse(&vars).err(),
            Some(ConfigError::Invalid("QUICKPAY_MODE"))
        );
        assert_eq!(
            parse_with("QUICKPAY_MODE", "sandbox").err(),
            Some(ConfigError::Invalid("QUICKPAY_MODE"))
        );
    }

    #[test]
    fn test_from_vars_rejects_mode_key_prefix_mismatch() {
        assert_eq!(
            parse_with("QUICKPAY_SECRET_KEY", &fake_secret_key("qp_live_")).err(),
            Some(ConfigError::Invalid("QUICKPAY_SECRET_KEY"))
        );

        let mut vars = valid_vars();
        vars.insert("QUICKPAY_MODE", "live".to_string());
        assert_eq!(
            parse(&vars).err(),
            Some(ConfigError::Invalid("QUICKPAY_SECRET_KEY"))
        );
    }

    #[test]
    fn test_from_vars_rejects_bare_or_missing_secret_key() {
        assert_eq!(
            parse_with("QUICKPAY_SECRET_KEY", "qp_test_").err(),
            Some(ConfigError::Invalid("QUICKPAY_SECRET_KEY"))
        );

        let mut vars = valid_vars();
        vars.remove("QUICKPAY_SECRET_KEY");
        assert_eq!(
            parse(&vars).err(),
            Some(ConfigError::Invalid("QUICKPAY_SECRET_KEY"))
        );
    }

    #[test]
    fn test_from_vars_rejects_bad_webhook_secret() {
        let short = "whsec_".to_string() + &"x".repeat(9);
        let no_prefix = "x".repeat(32);
        for value in [short.as_str(), no_prefix.as_str(), ""] {
            assert_eq!(
                parse_with("QUICKPAY_WEBHOOK_SECRET", value).err(),
                Some(ConfigError::Invalid("QUICKPAY_WEBHOOK_SECRET"))
            );
        }

        let minimum = "whsec_".to_string() + &"x".repeat(10);
        assert!(parse_with("QUICKPAY_WEBHOOK_SECRET", &minimum).is_ok());
    }

    #[test]
    fn test_from_vars_rejects_non_https_urls() {
        for value in [
            "http://example.invalid/success",
            "not a url",
            "/dashboard/recharge/success",
        ] {
            assert_eq!(
                parse_with("QUICKPAY_SUCCESS_URL", value).err(),
                Some(ConfigError::Invalid("QUICKPAY_SUCCESS_URL")),
                "{value}"
            );
            assert_eq!(
                parse_with("QUICKPAY_CANCEL_URL", value).err(),
                Some(ConfigError::Invalid("QUICKPAY_CANCEL_URL")),
                "{value}"
            );
        }
    }

    #[test]
    fn test_from_vars_reads_admin_only() {
        let config = parse_with("QUICKPAY_ADMIN_ONLY", "0")
            .expect("should parse")
            .expect("should be enabled");
        assert!(!config.admin_only);

        let config = parse_with("QUICKPAY_ADMIN_ONLY", "1")
            .expect("should parse")
            .expect("should be enabled");
        assert!(config.admin_only);
    }

    #[test]
    fn test_config_debug_redacts_secrets() {
        let config = parse(&valid_vars())
            .expect("should parse")
            .expect("should be enabled");
        let client = QuickPayClient::new(config).expect("should build client");

        let debug = format!("{client:?}");
        assert!(!debug.contains(&fake_secret_key("qp_test_")));
        assert!(!debug.contains(&fake_webhook_secret()));
    }

    #[test]
    fn test_admin_only_flag() {
        assert!(!admin_only_flag(Some("0")));
        assert!(admin_only_flag(None));
        assert!(admin_only_flag(Some("false")));
        assert!(admin_only_flag(Some("1")));
    }

    #[test]
    fn test_retrieve_error_is_outage() {
        assert!(RetrieveError::Unavailable.is_outage());
        assert!(!RetrieveError::Rejected(404).is_outage());
        assert!(!RetrieveError::InvalidResponse.is_outage());
        assert!(!RetrieveError::InvalidId.is_outage());
    }

    #[test]
    fn test_type5_visible_truth_table() {
        let cases = [
            (None, false, 1, false),
            (None, true, 1, false),
            (Some(true), false, 1, false),
            (Some(true), true, 1, true),
            (Some(true), true, 0, false),
            (Some(false), false, 1, true),
            (Some(false), true, 1, true),
            (Some(false), false, 0, false),
            (Some(false), true, 2, false),
        ];

        for (admin_only, is_admin, status, expected) in cases {
            assert_eq!(
                type5_visible(admin_only, is_admin, status),
                expected,
                "{admin_only:?} {is_admin} {status}"
            );
        }
    }

    /// A body sent to a type-5 package gets 404 unless the package is visible, then 400.
    #[test]
    fn test_type5_with_body_is_404_unless_visible() {
        let not_found = [
            (Some(true), false, 1),
            (None, true, 1),
            (None, false, 1),
            (Some(true), true, 0),
            (Some(false), false, 0),
        ];
        for (admin_only, is_admin, status) in not_found {
            assert!(
                !type5_visible(admin_only, is_admin, status),
                "{admin_only:?} {is_admin} {status}"
            );
        }

        let bad_request = [
            (Some(true), true, 1),
            (Some(false), true, 1),
            (Some(false), false, 1),
        ];
        for (admin_only, is_admin, status) in bad_request {
            assert!(
                type5_visible(admin_only, is_admin, status),
                "{admin_only:?} {is_admin} {status}"
            );
        }
    }

    #[test]
    fn test_type5_hidden_for_purchase_truth_table() {
        let cases = [
            (None, false, true),
            (None, true, false),
            (Some(true), false, true),
            (Some(true), true, false),
            (Some(false), false, false),
            (Some(false), true, false),
        ];

        for (admin_only, is_admin, expected) in cases {
            assert_eq!(
                type5_hidden_for_purchase(admin_only, is_admin),
                expected,
                "{admin_only:?} {is_admin}"
            );
        }
    }
}
