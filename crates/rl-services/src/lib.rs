#![forbid(unsafe_code)]
//! Outbound services (PLAN §6.10): fiat price, update check and IPFS asset
//! previews — each toggleable per wallet, all through ONE SOCKS5-aware HTTP
//! client (PLAN §4.2).
//!
//! Contract (P4-B4-1; decisions verified 11-02):
//!
//! * one [`reqwest`] client — SOCKS5 proxy with remote DNS (`socks5h`) when
//!   `CoreConfig.socks5` is set, 10 s timeout, one retry. There is no other
//!   HTTP client anywhere in the wallet.
//! * [`ServicesSettings`] rides on `rl_core::api::Settings` and is persisted
//!   per wallet like every other setting; it gates every request — a service
//!   that is off makes no request at all.
//! * IPFS previews are fetched only when an asset is opened; with the
//!   default `Ask` policy the first open asks the user.
//! * Unit tests run against a local mock server — zero network.

use std::time::Duration;

/// The CoinGecko simple-price endpoint (PLAN §6.10 default source; the
/// P4-B4 card verifies the sources).
pub const COINGECKO_SIMPLE_PRICE: &str = "https://api.coingecko.com/api/v3/simple/price";

/// The GitHub Releases endpoint of the Raptor Lite repo (latest release;
/// PLAN §6.10: daily check, shows a release-notes link, never auto-installs).
/// Default source pending the P4-B4 verification card.
pub const GITHUB_RELEASES_LATEST: &str =
    "https://api.github.com/repos/raptoreum/raptorlite/releases/latest";

/// The outbound services a wallet toggle can switch off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Service {
    /// Fiat price (CoinGecko simple-price).
    FiatPrice,
    /// Update check (GitHub Releases).
    UpdateCheck,
    /// IPFS asset preview (configured gateway).
    IpfsPreview,
}

/// IPFS preview policy (PLAN §6.10: a preview is fetched only when an asset
/// is opened, and the first open asks).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IpfsPreviews {
    /// Ask the user on first open (default).
    #[default]
    Ask,
    /// Fetch previews without asking.
    On,
    /// Never fetch previews.
    Off,
}

impl IpfsPreviews {
    /// The persisted form (`"ask"`, `"on"`, `"off"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::On => "on",
            Self::Off => "off",
        }
    }

    /// Parse the persisted form; `None` on an unknown (corrupt) value.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "ask" => Some(Self::Ask),
            "on" => Some(Self::On),
            "off" => Some(Self::Off),
            _ => None,
        }
    }
}

/// Per-wallet outbound-service settings (PLAN §6.10).
///
/// Rides on `rl_core::api::Settings`; `set_settings` persists every field
/// under `settings/services/*` in the wallet's shared `settings` table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServicesSettings {
    /// Fetch fiat prices (CoinGecko simple-price).
    pub fiat_price: bool,
    /// Fiat currency for prices (`"usd"` by default).
    pub fiat_currency: String,
    /// Check for wallet updates (GitHub Releases; never auto-installs).
    pub update_check: bool,
    /// IPFS preview policy (fetched only when an asset is opened).
    pub ipfs_previews: IpfsPreviews,
    /// Gateway used for IPFS previews (`https://ipfs.io` by default).
    pub ipfs_gateway: String,
}

impl Default for ServicesSettings {
    /// On by default (PLAN §6.10): price on, currency `"usd"`, update check
    /// on, previews [`IpfsPreviews::Ask`], gateway `https://ipfs.io`.
    fn default() -> Self {
        Self {
            fiat_price: true,
            fiat_currency: "usd".into(),
            update_check: true,
            ipfs_previews: IpfsPreviews::default(),
            ipfs_gateway: "https://ipfs.io".into(),
        }
    }
}

/// Errors from the service client. Library code returns these — nothing
/// here panics on network input (AGENTS.md rule 5).
#[derive(Debug, thiserror::Error)]
pub enum ServiceError {
    /// The wallet's toggle for this service is off (for
    /// [`Service::IpfsPreview`], the policy is [`IpfsPreviews::Off`]). Not
    /// a failure: the UI shows nothing.
    #[error("service disabled: {0:?}")]
    Disabled(Service),
    /// `CoreConfig.socks5` is not a `socks5://`/`socks5h://` URL.
    #[error("bad SOCKS5 proxy URL: {0}")]
    BadProxyUrl(String),
    /// A request failed in transport (connect, timeout, …) on both
    /// attempts — the client retries exactly once.
    #[error("request failed: {0}")]
    Http(#[source] reqwest::Error),
    /// The server answered a retryable status (5xx/429) on both attempts.
    #[error("server error: {0}")]
    HttpStatus(reqwest::StatusCode),
}

/// The wallet's one outbound HTTP client (PLAN §4.2 / §6.10).
///
/// Build one per wallet run from `CoreConfig.socks5` and the wallet's
/// [`ServicesSettings`]; every service request goes through it (decision
/// 1, 11-02: 10 s timeout, one retry, SOCKS5 with remote DNS).
#[derive(Clone)]
pub struct ServiceClient {
    inner: reqwest::Client,
    /// The effective proxy URL, normalised to `socks5h://` (remote DNS).
    proxy: Option<reqwest::Url>,
    /// The toggles this client enforces on every service call.
    settings: ServicesSettings,
}

impl ServiceClient {
    /// Decision-1 contract: 10 s timeout, one retry, and the SOCKS5 proxy
    /// with remote DNS when `socks5` is set.
    ///
    /// A `socks5://` URL is normalised to `socks5h://` so hostnames are
    /// resolved by the proxy (remote DNS), never locally; any other scheme
    /// (or an unparseable URL) is a typed [`ServiceError::BadProxyUrl`].
    pub fn new(socks5: Option<String>, settings: ServicesSettings) -> Result<Self, ServiceError> {
        let proxy = match socks5.as_deref() {
            None => None,
            Some(raw) => {
                let mut url = reqwest::Url::parse(raw)
                    .map_err(|e| ServiceError::BadProxyUrl(format!("{raw}: {e}")))?;
                match url.scheme() {
                    "socks5" => url.set_scheme("socks5h").map_err(|_| {
                        ServiceError::BadProxyUrl(format!(
                            "{raw}: cannot switch the scheme to socks5h"
                        ))
                    })?,
                    "socks5h" => {}
                    other => {
                        return Err(ServiceError::BadProxyUrl(format!(
                            "{raw}: unsupported scheme `{other}` (want socks5/socks5h)"
                        )));
                    }
                }
                Some(url)
            }
        };
        let mut builder = reqwest::Client::builder().timeout(Duration::from_secs(10));
        if let Some(url) = &proxy {
            builder = builder.proxy(reqwest::Proxy::all(url.clone()).map_err(ServiceError::Http)?);
        }
        let inner = builder.build().map_err(ServiceError::Http)?;
        Ok(Self {
            inner,
            proxy,
            settings,
        })
    }

    /// The effective proxy URL (`socks5h://host:port`) — `None` when
    /// `CoreConfig.socks5` was unset.
    pub fn socks5(&self) -> Option<&reqwest::Url> {
        self.proxy.as_ref()
    }

    /// The wallet's service toggles this client enforces.
    pub fn settings(&self) -> &ServicesSettings {
        &self.settings
    }

    /// One attempt at a request: transport errors and 5xx/429 statuses are
    /// failures; everything else (including 4xx — the caller interprets,
    /// e.g. a CoinGecko 404 = unknown coin id) is delivered.
    async fn attempt(&self, url: &str) -> Result<reqwest::Response, ServiceError> {
        let resp = self
            .inner
            .get(url)
            .send()
            .await
            .map_err(ServiceError::Http)?;
        let status = resp.status();
        if status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(ServiceError::HttpStatus(status));
        }
        Ok(resp)
    }

    /// A GET plus its one retry (decision 1). The request is rebuilt for
    /// the second attempt (`RequestBuilder` is not cloneable in reqwest
    /// 0.13); the first error is reported if both attempts fail.
    async fn send(&self, url: &str) -> Result<reqwest::Response, ServiceError> {
        match self.attempt(url).await {
            Ok(resp) => Ok(resp),
            Err(first) => self.attempt(url).await.map_err(|_| first),
        }
    }

    /// Fetch a URL as text. Ungated — the service methods below apply the
    /// wallet's toggles.
    pub async fn fetch_text(&self, url: &str) -> Result<String, ServiceError> {
        let resp = self.send(url).await?;
        resp.text().await.map_err(ServiceError::Http)
    }

    /// Fetch a URL as bytes (image previews, …). Ungated, like
    /// [`Self::fetch_text`].
    pub async fn fetch_bytes(&self, url: &str) -> Result<Vec<u8>, ServiceError> {
        let resp = self.send(url).await?;
        resp.bytes()
            .await
            .map_err(ServiceError::Http)
            .map(Vec::from)
    }

    /// Fiat price for a coin id (CoinGecko simple-price JSON body).
    ///
    /// Toggled off → [`ServiceError::Disabled`] without touching the
    /// network.
    pub async fn fiat_price(&self, coin_id: &str) -> Result<String, ServiceError> {
        if !self.settings.fiat_price {
            return Err(ServiceError::Disabled(Service::FiatPrice));
        }
        let url = format!(
            "{COINGECKO_SIMPLE_PRICE}?ids={coin_id}&vs_currencies={}",
            self.settings.fiat_currency
        );
        self.fetch_text(&url).await
    }

    /// Latest release metadata (GitHub Releases JSON body). Never
    /// auto-installs (PLAN §6.10).
    ///
    /// Toggled off → [`ServiceError::Disabled`] without touching the
    /// network.
    pub async fn update_check(&self) -> Result<String, ServiceError> {
        if !self.settings.update_check {
            return Err(ServiceError::Disabled(Service::UpdateCheck));
        }
        self.fetch_text(GITHUB_RELEASES_LATEST).await
    }

    /// Fetch an asset preview from the configured gateway.
    ///
    /// Toggles: [`IpfsPreviews::Off`] → [`ServiceError::Disabled`] without
    /// touching the network; `Ask` and `On` both fetch — the caller honours
    /// `Ask` by asking the user on first open (Michael, 11-02) and `On` by
    /// fetching straight away. Content validation (raster only, ≤ 2 MB,
    /// ≤ 2048 px, never SVG/HTML) lands with the IPFS work (B4-2).
    pub async fn ipfs_preview(&self, cid: &str) -> Result<Vec<u8>, ServiceError> {
        if self.settings.ipfs_previews == IpfsPreviews::Off {
            return Err(ServiceError::Disabled(Service::IpfsPreview));
        }
        let gateway = self.settings.ipfs_gateway.trim_end_matches('/');
        let url = format!("{gateway}/{cid}");
        self.fetch_bytes(&url).await
    }
}
