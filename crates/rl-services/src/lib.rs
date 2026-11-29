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

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

/// The CoinGecko simple-price endpoint (PLAN §6.10 default source; the
/// P4-B4 card verifies the sources).
pub const COINGECKO_SIMPLE_PRICE: &str = "https://api.coingecko.com/api/v3/simple/price";

/// The GitHub Releases endpoint of the Raptor Lite repo (latest release;
/// PLAN §6.10: daily check, shows a release-notes link, never
/// auto-installs). P4-B4-2 pins the verified repo (decision 2, 11-02):
/// `Vibin6up/raptor-lite`.
pub const GITHUB_RELEASES_LATEST: &str =
    "https://api.github.com/repos/Vibin6up/raptor-lite/releases/latest";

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
    /// The gateway answered but the content is not one of the allowed
    /// raster formats — previews are PNG/JPEG/WebP/GIF only (decision 3);
    /// SVG/HTML/text/unknown are refused, along with malformed image
    /// headers.
    #[error("not a raster image (PNG/JPEG/WebP/GIF only): {0}")]
    NotARasterImage(String),
    /// The preview exceeds [`MAX_PREVIEW_BYTES`] (declared Content-Length
    /// or the capped read).
    #[error("preview too large: {0} bytes (limit 2 MiB)")]
    ImageTooLarge(usize),
    /// The image header declares more than [`MAX_PREVIEW_DIMENSION`] px on
    /// a side.
    #[error("preview too big: {width}×{height} px (limit 2048 px per side)")]
    ImageTooBig { width: u32, height: u32 },
    /// A service body was not the expected JSON shape (price/update check).
    #[error("malformed JSON from service: {0}")]
    BadJson(String),
    /// The response body exceeded its per-use cap — 64 KiB for the
    /// price/release JSON, 256 KiB for the explorer rung,
    /// [`MAX_PREVIEW_BYTES`] for previews (P4F-9): refused by the declared
    /// Content-Length or by the capped read, so remote data never drives
    /// an unbounded allocation.
    #[error("body too large: {got} bytes (limit {cap} bytes)")]
    BodyTooLarge { got: usize, cap: usize },
    /// The persisted fiat currency is not exactly three lowercase letters
    /// (`^[a-z]{3}$`) — it is interpolated into the CoinGecko URL, so it
    /// is refused before the request goes out (P4F-9).
    #[error("invalid fiat currency: {0} (want three lowercase letters, a-z)")]
    BadCurrency(String),
    /// The release body's `html_url` does not point at the verified repo's
    /// release pages ([`RELEASE_PAGE_PREFIX`]) — a spoofed API response
    /// must not steer the release-notes link (P4F-9).
    #[error("release URL does not point at the verified repo: {0}")]
    BadReleaseUrl(String),
}

/// The preview size limits (PLAN §6.10 / decision 3, 11-02): at most 2 MiB
/// and at most 2048 px per side.
pub const MAX_PREVIEW_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_PREVIEW_DIMENSION: u32 = 2048;

/// The cap for the service JSON bodies (P4F-9): 64 KiB for the CoinGecko
/// price and GitHub release replies — a larger body is refused (declared
/// Content-Length or capped read) instead of buffered.
pub const MAX_SERVICE_JSON_BODY: usize = 64 * 1024;

/// The cap for the user-configured explorer rung's bodies (P4F-9): 256
/// KiB — larger than any documented `/api/asset` reply, small enough that
/// a hostile gateway cannot allocate arbitrarily.
pub const MAX_EXPLORER_BODY: usize = 256 * 1024;

/// The only release-page URLs the wallet surfaces (P4F-9): the verified
/// repo's release pages (P4-B4-2 pinned the repo; P6-W15 moved the pin to
/// `Vibin6up/raptor-lite` after the 11-22 rename, and the old owner is refused). A
/// spoofed `html_url` must not steer the release-notes link anywhere else.
pub const RELEASE_PAGE_PREFIX: &str = "https://github.com/Vibin6up/raptor-lite/releases/";

/// The service endpoints a [`ServiceClient`] talks to. Production uses
/// [`Default`] (the named consts); tests point both at a local mock.
#[derive(Clone, Debug)]
pub struct Endpoints {
    /// CoinGecko simple-price (see [`COINGECKO_SIMPLE_PRICE`]).
    pub coingecko_simple_price: String,
    /// GitHub Releases latest (see [`GITHUB_RELEASES_LATEST`]).
    pub github_releases_latest: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            coingecko_simple_price: COINGECKO_SIMPLE_PRICE.to_string(),
            github_releases_latest: GITHUB_RELEASES_LATEST.to_string(),
        }
    }
}

/// The shared service caches behind one [`ServiceClient`] (one wallet run =
/// one cache; clones share it): the 5-minute price (decision 1) and the
/// daily update check (decision 2 — a recorded failure still counts as the
/// day's one attempt).
#[derive(Debug)]
struct Caches {
    /// `(fetched_at, price)` — fresh while [`PRICE_CACHE_TTL`] holds.
    price: Mutex<Option<(Instant, f64)>>,
    /// `(last attempt, result-or-recorded-failure)` — at most one attempt
    /// per [`UPDATE_CACHE_TTL`] (24 h: "at most once a day", independent
    /// of the local date boundary).
    update: Mutex<Option<(Instant, Option<UpdateInfo>)>>,
}

impl Caches {
    fn new() -> Self {
        Self {
            price: Mutex::new(None),
            update: Mutex::new(None),
        }
    }
}

/// The price cache lifetime (decision 1: "cached 5 minutes").
const PRICE_CACHE_TTL: Duration = Duration::from_secs(5 * 60);

/// The update-check lifetime (decision 2: "at most once a day"): after an
/// attempt — success or recorded failure — no new attempt for 24 h.
const UPDATE_CACHE_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// The pause before the one retry when the first answer is a 429 rate
/// limit (P4F-9): back off instead of hammering a limiter that just told
/// us to slow down.
const RETRY_BACKOFF_429: Duration = Duration::from_millis(250);

/// Fiat price for RTM (CoinGecko simple-price; decision 1).
#[derive(Clone, Debug, PartialEq)]
pub struct FiatPrice {
    /// Price of one RTM in `currency`.
    pub price: f64,
    /// The fiat currency code (`"usd"` by default).
    pub currency: String,
}

/// The latest release of the Raptor Lite repo (GitHub Releases; decision 2).
/// Metadata only — nothing is ever downloaded or installed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateInfo {
    /// The release tag (e.g. `v0.9.0`).
    pub tag: String,
    /// The release page URL (the release-notes link).
    pub url: String,
    /// Whether the tag is strictly newer than the calling build.
    pub newer: bool,
}

/// A validated asset preview (decision 3): a raster image ≤ 2 MiB and ≤
/// 2048 px per side, its format detected from magic bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreviewImage {
    /// The detected format.
    pub format: ImageFormat,
    /// Width read from the image header (≤ [`MAX_PREVIEW_DIMENSION`]).
    pub width: u32,
    /// Height read from the image header (≤ [`MAX_PREVIEW_DIMENSION`]).
    pub height: u32,
    /// The full image bytes.
    pub bytes: Vec<u8>,
}

/// A raster image format previews may be in (decision 3: PNG/JPEG/WebP/GIF
/// only — never SVG or HTML).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageFormat {
    /// Portable Network Graphics.
    Png,
    /// JPEG.
    Jpeg,
    /// GIF (GIF87a/GIF89a).
    Gif,
    /// WebP (VP8/VP8L/VP8X).
    Webp,
}

impl ImageFormat {
    /// The lowercase name (`"png"`, `"jpeg"`, `"gif"`, `"webp"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpeg",
            Self::Gif => "gif",
            Self::Webp => "webp",
        }
    }
}

/// A content identifier accepted as an asset `referenceHash` (decision 3):
/// CIDv0 (base58 `Qm…`) and CIDv1 (multibase base32 `bafy…`/`B…`, sha2-256
/// multihash, any content codec). Parsing validates length and prefixes —
/// the digest bytes are never re-hashed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cid(String);

impl Cid {
    /// The CID string (gateway path form: `{gateway}/{cid}`).
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Parse and validate a CID string; [`CidError`] when it is not one.
    pub fn parse(s: &str) -> Result<Self, CidError> {
        // CIDv0: base58 of the 0x12 0x20 multihash — decoding the WHOLE
        // string yields it (the "Qm…" prefix is part of the base58
        // encoding, not a marker).
        if s.starts_with("Qm") {
            let decoded = base58_decode(s)?;
            if decoded.len() != 34 || decoded[0] != 0x12 || decoded[1] != 0x20 {
                return Err(CidError::Invalid(
                    "CIDv0 must be 0x12 0x20 || 32-byte sha2-256 digest".into(),
                ));
            }
            return Ok(Self(s.to_string()));
        }
        if s.len() >= 3 && (s.starts_with('b') || s.starts_with('B')) {
            let payload = base32_decode(&s[1..], s.starts_with('b'))?;
            let (_codec, mh_type, mh_len, digest) = read_multihash(&payload)?;
            if mh_type != 0x12 || mh_len != 0x20 {
                return Err(CidError::Invalid(
                    "CIDv1 must carry a sha2-256 (0x12) multihash of 32 bytes".into(),
                ));
            }
            debug_assert_eq!(digest.len(), 32);
            return Ok(Self(s.to_string()));
        }
        Err(CidError::Invalid(
            "want a CIDv0 (Qm…) or CIDv1 (b/B base32) CID".into(),
        ))
    }
}

/// `Cid::parse` refused the string.
#[derive(Debug, thiserror::Error)]
pub enum CidError {
    /// Not a valid CID (bad base58/base32 character, wrong prefix or
    /// multihash shape).
    #[error("not a valid CID: {0}")]
    Invalid(String),
}

/// The persisted fiat currency, validated before use (P4F-9): exactly
/// three lowercase letters (`^[a-z]{3}$`). It is interpolated into the
/// CoinGecko URL, so a value such as `usd&x_cg=1` or one with spaces
/// would change the request the server sees.
pub fn valid_fiat_currency(c: &str) -> bool {
    c.len() == 3 && c.bytes().all(|b| b.is_ascii_lowercase())
}

/// Whether a release `html_url` points at the verified repo's release
/// pages (P4F-9): `https://github.com/<owner>/<repo>/releases/…` for the
/// pinned repo. A spoofed API response must not steer the wallet's
/// release-notes link to a foreign page.
pub fn is_release_page_url(url: &str) -> bool {
    url.starts_with(RELEASE_PAGE_PREFIX) && url.len() > RELEASE_PAGE_PREFIX.len()
}

/// Whether a release `tag` (e.g. `v1.2.0`) is strictly newer than
/// `build_version` (e.g. `1.0.0-rc.1`), by semantic-version precedence
/// (finding 037; written in-house, no crate). A leading `v`/`V` and any
/// `+build` part are stripped. `major.minor.patch` compare numerically
/// (missing components count as 0). With equal cores a pre-release is
/// lower than none (`1.0.0-rc.1` < `1.0.0`); two pre-releases compare
/// their dot-separated identifiers left to right: numeric identifiers
/// numerically and below alphanumeric ones, text by ASCII, and a shorter
/// list that is a prefix of the other is lower. A tag (or build version)
/// that does not parse is never newer.
pub fn release_is_newer(tag: &str, build_version: &str) -> bool {
    use std::cmp::Ordering;

    /// `(major.minor.patch, pre-release identifiers)`.
    type Ver<'a> = ([u64; 3], Option<Vec<&'a str>>);

    fn parse(s: &str) -> Option<Ver<'_>> {
        let s = s.strip_prefix(['v', 'V']).unwrap_or(s);
        let s = s.split_once('+').map_or(s, |(v, _)| v);
        let (core_s, pre) = match s.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (s, None),
        };
        let nums: Vec<&str> = core_s.split('.').collect();
        if nums.len() > 3 {
            return None;
        }
        let mut core = [0u64; 3];
        for (slot, n) in core.iter_mut().zip(&nums) {
            if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            *slot = n.parse().ok()?;
        }
        let pre = match pre {
            None => None,
            Some(p) => {
                let ids: Vec<&str> = p.split('.').collect();
                if ids.iter().any(|i| i.is_empty()) {
                    return None;
                }
                Some(ids)
            }
        };
        Some((core, pre))
    }

    fn cmp_id(a: &str, b: &str) -> Ordering {
        let num = |s: &str| s.bytes().all(|c| c.is_ascii_digit());
        match (num(a), num(b)) {
            // Numbers numerically, without parsing (no overflow): leading
            // zeros trimmed, then the longer number is the larger.
            (true, true) => {
                let (a, b) = (a.trim_start_matches('0'), b.trim_start_matches('0'));
                a.len().cmp(&b.len()).then_with(|| a.cmp(b))
            }
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => a.cmp(b),
        }
    }

    let (Some((t_core, t_pre)), Some((b_core, b_pre))) = (parse(tag), parse(build_version)) else {
        return false;
    };
    let ord = t_core.cmp(&b_core).then_with(|| match (&t_pre, &b_pre) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(tp), Some(bp)) => tp
            .iter()
            .zip(bp)
            .map(|(x, y)| cmp_id(x, y))
            .find(|o| o.is_ne())
            .unwrap_or_else(|| tp.len().cmp(&bp.len())),
    });
    ord == Ordering::Greater
}

/// Read a response body to completion, refusing once it exceeds `max`
/// (P4F-9 — one helper for every body read in the service client): a
/// declared Content-Length above the cap is dropped before a single body
/// byte, and a lying declaration is stopped by the capped chunked read.
/// Buffered memory stays bounded by `max` plus one chunk.
async fn read_capped(mut resp: reqwest::Response, max: usize) -> Result<Vec<u8>, ServiceError> {
    if let Some(len) = resp
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<usize>().ok())
        && len > max
    {
        return Err(ServiceError::BodyTooLarge { got: len, cap: max });
    }
    let mut bytes: Vec<u8> = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(ServiceError::Http)? {
        bytes.extend_from_slice(&chunk);
        if bytes.len() > max {
            return Err(ServiceError::BodyTooLarge {
                got: bytes.len(),
                cap: max,
            });
        }
    }
    Ok(bytes)
}

/// The wallet's one outbound HTTP client (PLAN §4.2 / §6.10).
///
/// Build one per wallet run from `CoreConfig.socks5` and the wallet's
/// [`ServicesSettings`]; every service request goes through it (decision
/// 1, 11-02: 10 s timeout, one retry, SOCKS5 with remote DNS).
#[derive(Clone)]
pub struct ServiceClient {
    inner: reqwest::Client,
    /// P6-X101 (P6-AS9b-R F3): the same client following NO redirect — the
    /// asset-name check's only client (a hijacked explorer answer must not
    /// point the wallet at another host); see [`Self::fetch_text_no_redirect`].
    no_redirect: reqwest::Client,
    /// The effective proxy URL, normalised to `socks5h://` (remote DNS).
    proxy: Option<reqwest::Url>,
    /// The toggles this client enforces on every service call.
    settings: ServicesSettings,
    /// The endpoints this client talks to (the test seam
    /// [`Self::with_endpoints`] overrides them for the local mock).
    endpoints: Endpoints,
    /// The shared 5-minute price / daily update caches (clones share one).
    caches: Arc<Caches>,
}

impl ServiceClient {
    /// Decision-1 contract: 10 s timeout, one retry, and the SOCKS5 proxy
    /// with remote DNS when `socks5` is set. Endpoints are the production
    /// consts ([`Endpoints::default`]).
    ///
    /// A `socks5://` URL is normalised to `socks5h://` so hostnames are
    /// resolved by the proxy (remote DNS), never locally; any other scheme
    /// (or an unparseable URL) is a typed [`ServiceError::BadProxyUrl`].
    pub fn new(socks5: Option<String>, settings: ServicesSettings) -> Result<Self, ServiceError> {
        Self::with_endpoints(socks5, settings, Endpoints::default())
    }

    /// Build the client with explicit endpoints — the test seam: the
    /// mock-server suites point both at `http://127.0.0.1:<port>`
    /// (production always uses [`Self::new`]).
    pub fn with_endpoints(
        socks5: Option<String>,
        settings: ServicesSettings,
        endpoints: Endpoints,
    ) -> Result<Self, ServiceError> {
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
        let user_agent = format!(
            "RaptorLite/{} (https://github.com/Vibin6up/raptor-lite)",
            env!("CARGO_PKG_VERSION")
        );
        // One client per rung (P6-X101, P6-AS9b-R F3): the plain one keeps
        // following redirects (prices, the update check, IPFS); the
        // no-redirect one serves the asset-name check, so a hijacked
        // explorer answer may refuse the name but must not point the wallet
        // at a host the Settings row does not name. Both share the timeout,
        // the User-Agent (CoinGecko's CDN rejects the default) and the
        // SOCKS5 proxy.
        let build_client = |no_redirect: bool| -> Result<reqwest::Client, ServiceError> {
            let mut builder = reqwest::Client::builder()
                .timeout(Duration::from_secs(10))
                .user_agent(user_agent.clone());
            if no_redirect {
                builder = builder.redirect(reqwest::redirect::Policy::none());
            }
            if let Some(url) = &proxy {
                builder =
                    builder.proxy(reqwest::Proxy::all(url.clone()).map_err(ServiceError::Http)?);
            }
            builder.build().map_err(ServiceError::Http)
        };
        let no_redirect = build_client(true)?;
        let inner = build_client(false)?;
        Ok(Self {
            inner,
            no_redirect,
            proxy,
            settings,
            endpoints,
            caches: Arc::new(Caches::new()),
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
    async fn attempt(
        &self,
        client: &reqwest::Client,
        url: &str,
    ) -> Result<reqwest::Response, ServiceError> {
        let resp = client.get(url).send().await.map_err(ServiceError::Http)?;
        let status = resp.status();
        if status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(ServiceError::HttpStatus(status));
        }
        Ok(resp)
    }

    /// A GET plus its one retry (decision 1). The request is rebuilt for
    /// the second attempt (`RequestBuilder` is not cloneable in reqwest
    /// 0.13); the first error is reported if both attempts fail. A 429
    /// rate limit on the first answer is met with a short backoff before
    /// the retry (P4F-9) — the other statuses retry immediately.
    async fn send(&self, url: &str) -> Result<reqwest::Response, ServiceError> {
        self.send_on(&self.inner, url).await
    }

    /// The one retry on the given client (P6-X101: the redirect policy
    /// travels with the client, so the no-redirect rung retries too).
    async fn send_on(
        &self,
        client: &reqwest::Client,
        url: &str,
    ) -> Result<reqwest::Response, ServiceError> {
        let first = match self.attempt(client, url).await {
            Ok(resp) => return Ok(resp),
            Err(e) => e,
        };
        let is_429 = matches!(
            &first,
            ServiceError::HttpStatus(s) if *s == reqwest::StatusCode::TOO_MANY_REQUESTS
        );
        if is_429 {
            // A rate limit: back off before the one retry (P4F-9) so we
            // do not hammer a limiter that just told us to slow down.
            tokio::time::sleep(RETRY_BACKOFF_429).await;
        }
        self.attempt(client, url).await.map_err(|_| first)
    }

    /// Fetch a URL as text (P4F-9: the body is capped — 64 KiB for the
    /// two service endpoints, 256 KiB for the explorer rung; a lying
    /// Content-Length is stopped by the capped read). Ungated — the
    /// service methods below apply the wallet's toggles.
    pub async fn fetch_text(&self, url: &str) -> Result<String, ServiceError> {
        self.fetch_text_with(&self.inner, url).await
    }

    /// `fetch_text` without following redirects (P6-X101, P6-AS9b-R F3):
    /// the asset-name check's only client. A redirect answer is delivered
    /// AS IT IS (a 302 with no usable body), never a fetch of its
    /// `Location` — a hijacked explorer reply may refuse the name, it must
    /// not point the wallet at a host the Settings row does not name.
    /// Prices, the update check and IPFS keep following redirects.
    pub async fn fetch_text_no_redirect(&self, url: &str) -> Result<String, ServiceError> {
        self.fetch_text_with(&self.no_redirect, url).await
    }

    async fn fetch_text_with(
        &self,
        client: &reqwest::Client,
        url: &str,
    ) -> Result<String, ServiceError> {
        let resp = self.send_on(client, url).await?;
        let body = read_capped(resp, self.text_body_cap(url)).await?;
        String::from_utf8(body)
            .map_err(|e| ServiceError::BadJson(format!("response is not UTF-8: {e}")))
    }

    /// The body cap for a [`Self::fetch_text`] target (P4F-9): 64 KiB for
    /// the price/release JSON endpoints, 256 KiB for everything else (the
    /// user-configured explorer rung).
    fn text_body_cap(&self, url: &str) -> usize {
        if url.starts_with(self.endpoints.coingecko_simple_price.as_str())
            || url.starts_with(self.endpoints.github_releases_latest.as_str())
        {
            MAX_SERVICE_JSON_BODY
        } else {
            MAX_EXPLORER_BODY
        }
    }

    /// Fetch a URL as bytes (image previews, …) — the body is capped at
    /// [`MAX_PREVIEW_BYTES`], like [`Self::fetch_preview`] (P4F-9).
    /// Ungated, like [`Self::fetch_text`].
    pub async fn fetch_bytes(&self, url: &str) -> Result<Vec<u8>, ServiceError> {
        let resp = self.send(url).await?;
        read_capped(resp, MAX_PREVIEW_BYTES).await
    }

    /// Fiat price for a coin id (CoinGecko simple-price JSON body).
    ///
    /// Toggled off → [`ServiceError::Disabled`] without touching the
    /// network.
    pub async fn fiat_price(&self, coin_id: &str) -> Result<String, ServiceError> {
        if !self.settings.fiat_price {
            return Err(ServiceError::Disabled(Service::FiatPrice));
        }
        let currency = self.settings.fiat_currency.as_str();
        if !valid_fiat_currency(currency) {
            return Err(ServiceError::BadCurrency(currency.to_string()));
        }
        let url = format!(
            "{}?ids={coin_id}&vs_currencies={}",
            self.endpoints.coingecko_simple_price, self.settings.fiat_currency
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
        self.fetch_text(&self.endpoints.github_releases_latest)
            .await
    }

    /// Fetch an asset preview from the configured gateway.
    ///
    /// Toggles: [`IpfsPreviews::Off`] → [`ServiceError::Disabled`] without
    /// touching the network; `Ask` and `On` both fetch — the caller honours
    /// `Ask` by returning "needs consent" on first open (decision 3) and
    /// `On` by fetching straight away. This method returns the raw bytes;
    /// [`Self::fetch_preview`] is the validated form (raster only, ≤ 2 MB,
    /// ≤ 2048 px) that `Core::asset_preview` uses.
    pub async fn ipfs_preview(&self, cid: &str) -> Result<Vec<u8>, ServiceError> {
        if self.settings.ipfs_previews == IpfsPreviews::Off {
            return Err(ServiceError::Disabled(Service::IpfsPreview));
        }
        let gateway = self.settings.ipfs_gateway.trim_end_matches('/');
        let url = format!("{gateway}/{cid}");
        self.fetch_bytes(&url).await
    }

    /// The RTM price in the wallet's fiat currency (decision 1: CoinGecko
    /// simple-price for `raptoreum`, cached 5 minutes). `None` when the
    /// toggle is off or the check failed — the UI shows "—". No request
    /// is made at all while a fresh cache entry holds.
    pub async fn price(&self) -> Option<FiatPrice> {
        let currency = self.settings.fiat_currency.clone();
        if !self.settings.fiat_price {
            return None;
        }
        if let Some(p) = self.cached_price() {
            return Some(FiatPrice { price: p, currency });
        }
        let value = match self.coin_price("raptoreum", &currency).await {
            Ok(v) => v,
            Err(_) => return None,
        };
        self.store_price(value);
        Some(FiatPrice {
            price: value,
            currency,
        })
    }

    /// One CoinGecko simple-price fetch + parse into a single price (the
    /// network side of [`Self::price`]; the raw-body form is
    /// [`Self::fiat_price`]).
    async fn coin_price(&self, coin_id: &str, currency: &str) -> Result<f64, ServiceError> {
        if !valid_fiat_currency(currency) {
            return Err(ServiceError::BadCurrency(currency.to_string()));
        }
        let url = format!(
            "{}?ids={coin_id}&vs_currencies={currency}",
            self.endpoints.coingecko_simple_price
        );
        let body = self.fetch_text(&url).await?;
        let v: Value = serde_json::from_str(&body)
            .map_err(|e| ServiceError::BadJson(format!("{coin_id}: {e}")))?;
        v.get(coin_id)
            .and_then(|m| m.get(currency))
            .and_then(Value::as_f64)
            .ok_or_else(|| {
                ServiceError::BadJson(format!("no {currency} price for {coin_id} in the body"))
            })
    }

    /// A fresh cached price (within [`PRICE_CACHE_TTL`]).
    fn cached_price(&self) -> Option<f64> {
        let guard = self.caches.price.lock().unwrap_or_else(|p| p.into_inner());
        let entry = guard.as_ref()?;
        let (fetched_at, price) = *entry;
        (fetched_at.elapsed() < PRICE_CACHE_TTL).then_some(price)
    }

    fn store_price(&self, price: f64) {
        let mut guard = self.caches.price.lock().unwrap_or_else(|p| p.into_inner());
        *guard = Some((Instant::now(), price));
    }

    /// The latest release of the Raptor Lite repo (decision 2: GitHub
    /// Releases, at most once a day — a recorded failure still counts as
    /// the day's one attempt, so a bad day does not hammer the API).
    /// `None` when the toggle is off or the check failed. Never downloads
    /// or installs anything.
    pub async fn update_info(&self, build_version: &str) -> Option<UpdateInfo> {
        if !self.settings.update_check {
            return None;
        }
        {
            let guard = self.caches.update.lock().unwrap_or_else(|p| p.into_inner());
            if let Some((last, cached)) = guard.as_ref()
                && last.elapsed() < UPDATE_CACHE_TTL
            {
                return cached.clone();
            }
        }
        let info = self.latest_release(build_version).await.ok();
        {
            let mut guard = self.caches.update.lock().unwrap_or_else(|p| p.into_inner());
            *guard = Some((Instant::now(), info.clone()));
        }
        info
    }

    /// One GitHub latest-release fetch + parse (the network side of
    /// [`Self::update_info`]; the raw-body form is [`Self::update_check`]).
    async fn latest_release(&self, build_version: &str) -> Result<UpdateInfo, ServiceError> {
        let body = self
            .fetch_text(&self.endpoints.github_releases_latest)
            .await?;
        let v: Value = serde_json::from_str(&body)
            .map_err(|e| ServiceError::BadJson(format!("github releases: {e}")))?;
        let tag = v
            .get("tag_name")
            .and_then(Value::as_str)
            .ok_or_else(|| ServiceError::BadJson("no tag_name in the release body".into()))?
            .to_string();
        let url = v
            .get("html_url")
            .and_then(Value::as_str)
            .ok_or_else(|| ServiceError::BadJson("no html_url in the release body".into()))?
            .to_string();
        // P4F-9: a spoofed body must not steer the release-notes link —
        // the URL has to point at the verified repo's release pages.
        if !is_release_page_url(&url) {
            return Err(ServiceError::BadReleaseUrl(url));
        }
        let newer = release_is_newer(&tag, build_version);
        Ok(UpdateInfo { tag, url, newer })
    }

    /// Fetch an asset preview from the configured gateway with the
    /// decision-3 validation:
    /// * only when previews are not [`IpfsPreviews::Off`];
    /// * at most [`MAX_PREVIEW_BYTES`] — refused early by Content-Length
    ///   and re-checked by a capped read (a lying header still stops);
    /// * raster formats only, detected from magic bytes (PNG/JPEG/WebP/
    ///   GIF) — never SVG or HTML;
    /// * at most [`MAX_PREVIEW_DIMENSION`] px per side, read from the
    ///   image header bytes (no image decoders — no new dependency).
    pub async fn fetch_preview(&self, cid: &str) -> Result<PreviewImage, ServiceError> {
        if self.settings.ipfs_previews == IpfsPreviews::Off {
            return Err(ServiceError::Disabled(Service::IpfsPreview));
        }
        let gateway = self.settings.ipfs_gateway.trim_end_matches('/');
        let url = format!("{gateway}/{cid}");
        let resp = self.send(&url).await?;
        // The shared capped read (P4F-9): a declared size above the cap
        // is dropped before a single body byte, a lying header stops the
        // read; the preview keeps its `ImageTooLarge` error shape.
        let bytes = read_capped(resp, MAX_PREVIEW_BYTES)
            .await
            .map_err(|e| match e {
                ServiceError::BodyTooLarge { got, .. } => ServiceError::ImageTooLarge(got),
                other => other,
            })?;
        let format = detect_format(&bytes).ok_or_else(|| {
            ServiceError::NotARasterImage(format!("first bytes: {}", hex_prefix(&bytes)))
        })?;
        let (width, height) = image_dimensions(format, &bytes).ok_or_else(|| {
            ServiceError::NotARasterImage(format!("malformed {} header", format.as_str()))
        })?;
        if width > MAX_PREVIEW_DIMENSION || height > MAX_PREVIEW_DIMENSION {
            return Err(ServiceError::ImageTooBig { width, height });
        }
        Ok(PreviewImage {
            format,
            width,
            height,
            bytes,
        })
    }
}

// ---------------------------------------------------------------------------
// preview content validation (decision 3) — pure functions over bytes

/// Detect the raster format from magic bytes (never by file name or
/// Content-Type: SVG/HTML/text/unknown fall through to `None`).
pub fn detect_format(bytes: &[u8]) -> Option<ImageFormat> {
    if bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some(ImageFormat::Png)
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(ImageFormat::Jpeg)
    } else if bytes.len() >= 6
        && bytes.starts_with(b"GIF8")
        && matches!(bytes[4], b'7' | b'9')
        && bytes[5] == b'a'
    {
        Some(ImageFormat::Gif)
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some(ImageFormat::Webp)
    } else {
        None
    }
}

/// Read `(width, height)` from the format's header bytes; `None` when the
/// header is missing or malformed.
pub fn image_dimensions(format: ImageFormat, bytes: &[u8]) -> Option<(u32, u32)> {
    match format {
        // PNG: 8-byte signature, then the first chunk must be IHDR —
        // length(4 BE) "IHDR" width(4 BE) height(4 BE).
        ImageFormat::Png => {
            if bytes.len() >= 24 && &bytes[12..16] == b"IHDR" {
                Some((be32(&bytes[16..20]), be32(&bytes[20..24])))
            } else {
                None
            }
        }
        // GIF: "GIF87a"/"GIF89a", then width(u16 LE) height(u16 LE) at 6.
        ImageFormat::Gif => {
            if bytes.len() >= 10 {
                Some((le16(&bytes[6..8]) as u32, le16(&bytes[8..10]) as u32))
            } else {
                None
            }
        }
        ImageFormat::Jpeg => jpeg_dimensions(bytes),
        ImageFormat::Webp => webp_dimensions(bytes),
    }
}

/// JPEG: after the SOI (`FFD8`) the stream is segments `FF <marker>`; the
/// SOFn markers (C0–CF, minus DHT/JPG/DAC) carry height/width (u16 BE)
/// right after the segment length.
fn jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    let mut pos = 2;
    while pos + 4 <= bytes.len() {
        if bytes[pos] != 0xFF {
            return None;
        }
        let marker = bytes[pos + 1];
        if (0xC0..=0xCF).contains(&marker) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
            // SOFn: length(2), precision(1), height(2 BE), width(2 BE). The
            // loop only guarantees pos..pos+4; the SOFn payload runs to pos+8,
            // so a truncated SOFn is a malformed header (`None`), never a panic.
            let payload = bytes.get(pos + 5..pos + 9)?;
            let h = be16(&payload[0..2]) as u32;
            let w = be16(&payload[2..4]) as u32;
            return Some((w, h));
        }
        match marker {
            // EOI / SOS before a SOFn: the header is gone.
            0xD9 | 0xDA => return None,
            // SOI, TEM and standalone restart markers: no length field.
            0xD8 | 0x01 | 0xD0..=0xD7 => pos += 2,
            _ => {
                let len = be16(&bytes[pos + 2..pos + 4]) as usize;
                if len < 2 {
                    return None;
                }
                pos += 2 + len;
            }
        }
    }
    None
}

/// WebP container: RIFF(4) size(4) WEBP(4) fourcc(4) payload — VP8
/// (lossy), VP8L (lossless) and VP8X (extended) each carry the size in
/// their own first bytes.
fn webp_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 30 {
        return None;
    }
    match &bytes[12..16] {
        // VP8X: width-1 (24-bit LE @24), height-1 (24-bit LE @27).
        b"VP8X" => {
            let w = u32::from_le_bytes([bytes[24], bytes[25], bytes[26], 0]) + 1;
            let h = u32::from_le_bytes([bytes[27], bytes[28], bytes[29], 0]) + 1;
            Some((w, h))
        }
        // VP8L: signature 0x2F @20, then the 14-bit width-1 / height-1 bit
        // pack (WebP lossless spec).
        b"VP8L" => {
            if bytes[20] != 0x2F {
                return None;
            }
            let w = (((bytes[21] & 0x3F) as u32) << 8 | bytes[22] as u32) + 1;
            let h = (((bytes[23] & 0x03) as u32) << 10
                | (bytes[24] as u32) << 2
                | (bytes[25] >> 6) as u32)
                + 1;
            Some((w, h))
        }
        // VP8 (lossy): frame tag(3) + start code 9D 01 2A, then
        // width/height u16 LE, each masked to its 14 bits.
        b"VP8 " => {
            let w = le16(&bytes[22..24]) as u32 & 0x3FFF;
            let h = le16(&bytes[24..26]) as u32 & 0x3FFF;
            Some((w, h))
        }
        _ => None,
    }
}

fn be16(b: &[u8]) -> u16 {
    u16::from_be_bytes([b[0], b[1]])
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

fn le16(b: &[u8]) -> u16 {
    u16::from_le_bytes([b[0], b[1]])
}

/// The first up-to-8 bytes as a short hex string (error messages; never a
/// secret, just content bytes).
fn hex_prefix(bytes: &[u8]) -> String {
    bytes
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------------------
// CID parsing (decision 3) — no new dependency: base58/base32/varint by hand

/// The base58 alphabet (Bitcoin; CIDv0 `Qm…` CIDs use it).
const B58: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

/// Decode a base58 string to bytes (leading `1`s are zero bytes).
fn base58_decode(input: &str) -> Result<Vec<u8>, CidError> {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::new();
    for &b in bytes {
        let digit = B58
            .iter()
            .position(|&c| c == b)
            .ok_or_else(|| CidError::Invalid(format!("invalid base58 character `{b:?}`")))?;
        let mut carry = digit as u64;
        for byte in out.iter_mut().rev() {
            let v = (*byte as u64) * 58 + carry;
            *byte = (v & 0xFF) as u8;
            carry = v >> 8;
        }
        while carry > 0 {
            out.insert(0, (carry & 0xFF) as u8);
            carry >>= 8;
        }
    }
    for &b in bytes {
        if b != b'1' {
            break;
        }
        out.insert(0, 0);
    }
    Ok(out)
}

/// Decode an RFC 4648 base32 string (no padding required; a trailing
/// `=` run is skipped) to bytes. `lowercase` selects the alphabet.
fn base32_decode(input: &str, lowercase: bool) -> Result<Vec<u8>, CidError> {
    let alpha: &str = if lowercase {
        "abcdefghijklmnopqrstuvwxyz234567"
    } else {
        "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567"
    };
    let mut acc: u64 = 0;
    let mut nbits = 0u32;
    let mut out = Vec::new();
    for ch in input.trim_end_matches('=').chars() {
        let v = alpha
            .find(ch)
            .ok_or_else(|| CidError::Invalid(format!("invalid base32 character `{ch}`")))?
            as u64;
        acc = (acc << 5) | v;
        nbits += 5;
        if nbits >= 8 {
            nbits -= 8;
            out.push((acc >> nbits) as u8);
        }
    }
    Ok(out)
}

/// Read one LEB128 unsigned varint.
fn read_varint(b: &[u8]) -> Result<(u64, usize), CidError> {
    let mut v: u64 = 0;
    let mut shift = 0u32;
    let mut i = 0;
    loop {
        let byte = *b
            .get(i)
            .ok_or_else(|| CidError::Invalid("truncated varint".into()))?;
        i += 1;
        v |= ((byte & 0x7F) as u64) << shift;
        if byte & 0x80 == 0 {
            break;
        }
        shift += 7;
        if shift >= 63 {
            return Err(CidError::Invalid("varint too long".into()));
        }
    }
    Ok((v, i))
}

/// Split a CIDv1 payload into (content codec, multihash type, multihash
/// length, digest bytes).
fn read_multihash(b: &[u8]) -> Result<(u64, u64, u64, &[u8]), CidError> {
    let (codec, n1) = read_varint(b)?;
    let (mh_type, n2) = read_varint(&b[n1..])?;
    let (mh_len, n3) = read_varint(&b[n1 + n2..])?;
    let rest = &b[n1 + n2 + n3..];
    if rest.len() != mh_len as usize {
        return Err(CidError::Invalid(format!(
            "multihash declares {mh_len} bytes but {} are present",
            rest.len()
        )));
    }
    Ok((codec, mh_type, mh_len, rest))
}

#[cfg(test)]
mod tests {
    //! Unit tests run a mock HTTP server on 127.0.0.1 (zero network
    //! beyond localhost, PLAN §6.10).

    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    use super::{ServiceClient, ServicesSettings};

    /// A two-path mock: `/redirect` answers 302 to `Location: /target`;
    /// `/target` answers 200 with its body. Both hit counts are kept.
    struct RedirectMock {
        base: String,
        redirects: std::sync::Arc<AtomicUsize>,
        targets: std::sync::Arc<AtomicUsize>,
    }

    fn start_redirect_mock() -> RedirectMock {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let redirects = std::sync::Arc::new(AtomicUsize::new(0));
        let targets = std::sync::Arc::new(AtomicUsize::new(0));
        let (r, t) = (redirects.clone(), targets.clone());
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut buf: Vec<u8> = Vec::new();
                let mut chunk = [0u8; 512];
                while buf.len() < 8192 && !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        Err(_) => break,
                    }
                }
                let head = String::from_utf8_lossy(&buf).to_string();
                let path = head
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_string();
                let resp = if path == "/redirect" {
                    r.fetch_add(1, Ordering::SeqCst);
                    "HTTP/1.1 302 Found\r\nLocation: /target\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_owned()
                } else if path == "/target" {
                    t.fetch_add(1, Ordering::SeqCst);
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 5\r\nConnection: close\r\n\r\ntaken"
                        .to_owned()
                } else {
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_owned()
                };
                if stream.write_all(resp.as_bytes()).is_err() {
                    continue;
                }
                let _ = stream.flush();
            }
        });
        RedirectMock {
            base: format!("http://{addr}"),
            redirects,
            targets,
        }
    }

    /// P6-X101 (P6-AS9b-R F3): the asset-name check never follows a
    /// redirect — the 302 to another path IS the answer (an empty body,
    /// which the caller reads as "unknown"), and the second path is never
    /// asked. The plain rung keeps following: prices, the update check and
    /// IPFS rely on their redirects.
    #[tokio::test]
    async fn the_name_check_never_follows_a_redirect() {
        let mock = start_redirect_mock();
        let client = ServiceClient::new(None, ServicesSettings::default()).unwrap();
        let body = client
            .fetch_text_no_redirect(&format!("{}/redirect", mock.base))
            .await
            .unwrap();
        assert_eq!(body, "", "the 302's own answer, not the target's");
        assert_eq!(mock.redirects.load(Ordering::SeqCst), 1);
        assert_eq!(
            mock.targets.load(Ordering::SeqCst),
            0,
            "the second path is never asked"
        );
        // The plain rung still follows the same redirect.
        let followed = client
            .fetch_text(&format!("{}/redirect", mock.base))
            .await
            .unwrap();
        assert_eq!(followed, "taken");
        assert_eq!(mock.targets.load(Ordering::SeqCst), 1);
    }
}
