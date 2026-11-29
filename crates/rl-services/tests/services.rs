//! P4-B4-1 acceptance for `rl-services` (PLAN §6.10): one SOCKS5-aware
//! client, per-service toggles, zero network — every request goes to a
//! local mock HTTP server on 127.0.0.1 (an ephemeral port per server).

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rl_services::{
    Cid, Endpoints, ImageFormat, IpfsPreviews, MAX_EXPLORER_BODY, MAX_PREVIEW_BYTES,
    MAX_SERVICE_JSON_BODY, RELEASE_PAGE_PREFIX, Service, ServiceClient, ServiceError,
    ServicesSettings, detect_format, image_dimensions, is_release_page_url, release_is_newer,
    valid_fiat_currency,
};

/// A minimal single-threaded HTTP/1.1 mock on 127.0.0.1 (ephemeral port).
///
/// Every request gets `ok_status` back, except the first `flaky` requests,
/// which get 500 — so the suite can prove the client retries exactly once.
/// Hit counts and request paths are recorded for the assertions.
struct Mock {
    base: String,
    hits: Arc<AtomicUsize>,
    paths: Arc<Mutex<Vec<String>>>,
}

fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        404 => "Not Found",
        500 => "Internal Server Error",
        _ => "OK",
    }
}

fn start_mock(ok_status: u16, flaky: usize) -> Mock {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let paths = Arc::new(Mutex::new(Vec::new()));
    let (h_hits, h_paths) = (hits.clone(), paths.clone());
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            // Read the request head (bounded; the path sits in the first
            // line, and the whole head is tiny for these GETs).
            let mut buf: Vec<u8> = Vec::new();
            let mut chunk = [0u8; 512];
            while buf.len() < 8192 && !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    Err(_) => break,
                }
            }
            let head = String::from_utf8_lossy(&buf);
            let path = head
                .split_whitespace()
                .nth(1)
                .unwrap_or_default()
                .to_string();
            let n = h_hits.fetch_add(1, Ordering::SeqCst);
            let status = if n < flaky { 500 } else { ok_status };
            let body = format!("{{\"hit\":{n}}}");
            let resp = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n{body}",
                reason = status_reason(status),
                len = body.len(),
            );
            if stream.write_all(resp.as_bytes()).is_err() {
                continue;
            }
            let _ = stream.flush();
            h_paths.lock().unwrap().push(path);
        }
    });
    Mock {
        base: format!("http://{addr}"),
        hits,
        paths,
    }
}

#[test]
fn defaults_match_the_verified_contract() {
    // PLAN §6.10 + decision 2 (11-02): on by default.
    let s = ServicesSettings::default();
    assert!(s.fiat_price, "fiat price is on by default");
    assert_eq!(s.fiat_currency, "usd");
    assert!(s.update_check, "update check is on by default");
    assert_eq!(s.ipfs_previews, IpfsPreviews::Ask);
    assert_eq!(s.ipfs_gateway, "https://ipfs.io");
    assert_eq!(IpfsPreviews::default(), IpfsPreviews::Ask);
    // The persisted form round-trips.
    for v in [IpfsPreviews::Ask, IpfsPreviews::On, IpfsPreviews::Off] {
        assert_eq!(IpfsPreviews::parse(v.as_str()), Some(v));
    }
    assert!(
        IpfsPreviews::parse("bogus").is_none(),
        "corrupt value parses to None"
    );
}

#[test]
fn socks5_setting_passes_through_with_remote_dns() {
    // Decision 1: when CoreConfig.socks5 is set the client uses the proxy
    // with remote DNS — a plain `socks5://` URL is normalised to
    // `socks5h://` (resolved by the proxy, not locally).
    for raw in ["socks5://127.0.0.1:9050", "socks5h://127.0.0.1:9050"] {
        let c = ServiceClient::new(Some(raw.to_string()), ServicesSettings::default()).unwrap();
        assert_eq!(
            c.socks5().map(|u| u.as_str().to_string()),
            Some("socks5h://127.0.0.1:9050".into()),
            "`{raw}` must land as socks5h (remote DNS)"
        );
    }
    // Unset: no proxy.
    let c = ServiceClient::new(None, ServicesSettings::default()).unwrap();
    assert!(c.socks5().is_none());
    // Anything that is not a SOCKS5 URL is a typed error, never a panic.
    assert!(matches!(
        ServiceClient::new(
            Some("http://127.0.0.1:8080".into()),
            ServicesSettings::default()
        ),
        Err(ServiceError::BadProxyUrl(_))
    ));
    assert!(matches!(
        ServiceClient::new(Some("not a url".into()), ServicesSettings::default()),
        Err(ServiceError::BadProxyUrl(_))
    ));
}

#[tokio::test]
async fn disabled_services_make_no_request() {
    let m = start_mock(200, 0);

    let off_fiat = ServiceClient::new(
        None,
        ServicesSettings {
            fiat_price: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(matches!(
        off_fiat.fiat_price("raptoreum").await,
        Err(ServiceError::Disabled(Service::FiatPrice))
    ));

    let off_update = ServiceClient::new(
        None,
        ServicesSettings {
            update_check: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(matches!(
        off_update.update_check().await,
        Err(ServiceError::Disabled(Service::UpdateCheck))
    ));

    let off_preview = ServiceClient::new(
        None,
        ServicesSettings {
            ipfs_previews: IpfsPreviews::Off,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(matches!(
        off_preview.ipfs_preview("QmPreview").await,
        Err(ServiceError::Disabled(Service::IpfsPreview))
    ));

    assert_eq!(
        m.hits.load(Ordering::SeqCst),
        0,
        "a service that is off must not touch the network"
    );
    assert!(m.paths.lock().unwrap().is_empty());
}

#[tokio::test]
async fn enabled_requests_go_and_one_retry_covers_a_flaky_server() {
    // First request: 500, second: 200 — the client must retry exactly once
    // and deliver the second body (decision 1: one retry).
    let m = start_mock(200, 1);
    let c = ServiceClient::new(None, ServicesSettings::default()).unwrap();
    let body = c.fetch_text(&format!("{}/a", m.base)).await.unwrap();
    assert_eq!(body, r#"{"hit":1}"#);
    assert_eq!(m.hits.load(Ordering::SeqCst), 2, "one retry, no more");

    // Both attempts 500: a typed status error after exactly two tries.
    let m2 = start_mock(500, 2);
    let c2 = ServiceClient::new(None, ServicesSettings::default()).unwrap();
    assert!(matches!(
        c2.fetch_text(&format!("{}/b", m2.base)).await,
        Err(ServiceError::HttpStatus(s)) if s.as_u16() == 500
    ));
    assert_eq!(m2.hits.load(Ordering::SeqCst), 2, "exactly one retry");
}

#[tokio::test]
async fn ipfs_preview_uses_the_configured_gateway() {
    let m = start_mock(200, 0);

    // `On`: fetch straight away.
    let on = ServiceClient::new(
        None,
        ServicesSettings {
            ipfs_gateway: m.base.clone(),
            ipfs_previews: IpfsPreviews::On,
            ..Default::default()
        },
    )
    .unwrap();
    let bytes = on.ipfs_preview("QmPreview").await.unwrap();
    assert_eq!(std::str::from_utf8(&bytes).unwrap(), r#"{"hit":0}"#);
    assert_eq!(*m.paths.lock().unwrap(), vec!["/QmPreview"]);

    // A trailing slash in the gateway stays a single separator.
    let slashed = ServiceClient::new(
        None,
        ServicesSettings {
            ipfs_gateway: format!("{}/", m.base),
            ipfs_previews: IpfsPreviews::On,
            ..Default::default()
        },
    )
    .unwrap();
    slashed.ipfs_preview("QmPreview").await.unwrap();
    assert_eq!(*m.paths.lock().unwrap(), vec!["/QmPreview", "/QmPreview"]);

    // `Ask`: the client fetches too — the caller asked the user first
    // (first open asks, the owner, 11-02).
    let ask = ServiceClient::new(
        None,
        ServicesSettings {
            ipfs_gateway: m.base.clone(),
            ipfs_previews: IpfsPreviews::Ask,
            ..Default::default()
        },
    )
    .unwrap();
    ask.ipfs_preview("QmPreview").await.unwrap();
    assert_eq!(
        *m.paths.lock().unwrap(),
        vec!["/QmPreview", "/QmPreview", "/QmPreview"]
    );
}

// ---------------------------------------------------------------------------
// P4-B4-2: the routing mock (per-path status/body, binary bodies allowed)

/// How the `Content-Length` header of a route's response is emitted.
#[derive(Clone, Copy)]
enum Cl {
    /// The actual body length (the normal case).
    Actual,
    /// No header — the body ends at EOF (`Connection: close`).
    Omit,
    /// A lying declaration (the oversize-early test).
    Declared(usize),
}

/// One route: exact path, status, content type, body, first-`flaky` hits
/// answer 500, and the Content-Length mode.
type RouteDef = (String, u16, &'static str, Vec<u8>, usize, Cl);

/// A per-path mock server: each exact path gets its configured
/// response; unknown paths get 404. Hit counts are tracked per path.
struct Router {
    base: String,
    hits: std::collections::HashMap<String, Arc<AtomicUsize>>,
}

impl Router {
    fn hit(&self, path: &str) -> usize {
        self.hits
            .get(path)
            .map(|h| h.load(Ordering::SeqCst))
            .unwrap_or(0)
    }
}

fn start_router(routes: Vec<RouteDef>) -> Router {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let hits: std::collections::HashMap<String, Arc<AtomicUsize>> = routes
        .iter()
        .map(|(p, _, _, _, _, _)| (p.clone(), Arc::new(AtomicUsize::new(0))))
        .collect();
    let (routes_owned, hits_owned) = (routes, hits.clone());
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
            let head = String::from_utf8_lossy(&buf);
            let path = head
                .split_whitespace()
                .nth(1)
                .unwrap_or_default()
                .to_string();
            let (cl, ctype, body, status) = match routes_owned
                .iter()
                .position(|(p, _, _, _, _, _)| p == &path)
            {
                Some(i) => {
                    let (p, s, c, b, flaky, clm) = &routes_owned[i];
                    let n = hits_owned.get(p).unwrap().fetch_add(1, Ordering::SeqCst);
                    let st = if n < *flaky { 500 } else { *s };
                    (*clm, *c, b.as_slice(), st)
                }
                None => (Cl::Actual, "text/plain", &b"not found"[..], 404),
            };
            let len_header = match cl {
                Cl::Actual => format!("Content-Length: {}\r\n", body.len()),
                Cl::Omit => String::new(),
                Cl::Declared(n) => format!("Content-Length: {n}\r\n"),
            };
            let resp = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: {ctype}\r\n{len}Connection: close\r\n\r\n",
                reason = status_reason(status),
                len = len_header,
            );
            if stream.write_all(resp.as_bytes()).is_err() {
                continue;
            }
            let _ = stream.write_all(body);
            let _ = stream.flush();
        }
    });
    Router {
        base: format!("http://{addr}"),
        hits,
    }
}

// ---------------------------------------------------------------------------
// P4-B4-2: image-header builders (real header bytes, no decoders)

fn png_header(width: u32, height: u32) -> Vec<u8> {
    let mut v = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
    v.extend_from_slice(&13u32.to_be_bytes()); // IHDR chunk length
    v.extend_from_slice(b"IHDR");
    v.extend_from_slice(&width.to_be_bytes());
    v.extend_from_slice(&height.to_be_bytes());
    v.extend_from_slice(&[8, 0, 0, 0, 0, 0, 0, 0]); // bit depth et al.
    v
}

fn jpeg_header(width: u16, height: u16) -> Vec<u8> {
    let mut v = vec![0xFF, 0xD8]; // SOI
    // APP0 (JFIF): length 16 incl. itself, 14 payload bytes.
    v.extend_from_slice(&[0xFF, 0xE0]);
    v.extend_from_slice(&16u16.to_be_bytes());
    v.extend_from_slice(b"JFIF\0");
    v.extend_from_slice(&[1, 1, 0, 0, 1, 0, 1, 0, 0]);
    // SOF0: length 17 incl. itself, precision 8, then h/w (u16 BE), nc=3.
    v.extend_from_slice(&[0xFF, 0xC0]);
    v.extend_from_slice(&17u16.to_be_bytes());
    v.push(8);
    v.extend_from_slice(&height.to_be_bytes());
    v.extend_from_slice(&width.to_be_bytes());
    v.push(3);
    v.extend_from_slice(&[1, 0x11, 1, 2, 0x11, 1, 3, 0x11, 1]);
    v
}

fn gif_header(width: u16, height: u16) -> Vec<u8> {
    let mut v = b"GIF89a".to_vec();
    v.extend_from_slice(&width.to_le_bytes());
    v.extend_from_slice(&height.to_le_bytes());
    v.push(0);
    v
}

fn webp_vp8x_header(width: u32, height: u32) -> Vec<u8> {
    let mut v = b"RIFF".to_vec();
    v.extend_from_slice(&20u32.to_le_bytes()); // RIFF payload size
    v.extend_from_slice(b"WEBPVP8X");
    v.extend_from_slice(&16u32.to_le_bytes()); // VP8X chunk payload size
    v.push(0); // flags
    v.extend_from_slice(&[0; 3]); // reserved
    let w = (width - 1).to_le_bytes();
    let h = (height - 1).to_le_bytes();
    v.extend_from_slice(&w[..3]);
    v.extend_from_slice(&h[..3]);
    v.extend_from_slice(&[0; 5]); // colour info et al.
    v
}

/// Point both production endpoints at the mock (the test seam).
fn mock_endpoints(base: &str) -> Endpoints {
    Endpoints {
        coingecko_simple_price: format!("{base}/coingecko"),
        github_releases_latest: format!("{base}/github"),
    }
}

// ---------------------------------------------------------------------------
// decision 1: price (CoinGecko, 5-minute cache, failure → None)

#[tokio::test]
async fn price_fetches_parses_and_caches_for_5_minutes() {
    let m = start_router(vec![(
        "/coingecko?ids=raptoreum&vs_currencies=usd".into(),
        200,
        "application/json",
        br#"{"raptoreum":{"usd":0.42}}"#.to_vec(),
        0,
        Cl::Actual,
    )]);
    let c =
        ServiceClient::with_endpoints(None, ServicesSettings::default(), mock_endpoints(&m.base))
            .unwrap();
    let p1 = c.price().await.expect("price available");
    assert_eq!(p1.price, 0.42);
    assert_eq!(p1.currency, "usd");
    let p2 = c.price().await.expect("second call");
    assert_eq!(p2.price, 0.42);
    assert_eq!(
        m.hit("/coingecko?ids=raptoreum&vs_currencies=usd"),
        1,
        "5-minute cache: one request for two calls"
    );
    // A clone shares the same cache (one wallet run = one cache).
    let p3 = c.clone().price().await.expect("clone shares the cache");
    assert_eq!(p3.price, 0.42);
    assert_eq!(m.hit("/coingecko?ids=raptoreum&vs_currencies=usd"), 1);
}

#[tokio::test]
async fn price_off_returns_none_without_a_request() {
    let m = start_router(vec![]);
    let c = ServiceClient::with_endpoints(
        None,
        ServicesSettings {
            fiat_price: false,
            ..Default::default()
        },
        mock_endpoints(&m.base),
    )
    .unwrap();
    assert!(
        c.price().await.is_none(),
        "toggle off → None (UI shows “—”)"
    );
    assert_eq!(m.hits.len(), 0, "no request at all");
}

#[tokio::test]
async fn price_failure_returns_none_and_is_not_cached() {
    // First two hits 500 (a check = one request + one retry): a failed
    // price is NOT cached — the next call retries and succeeds.
    let m = start_router(vec![(
        "/coingecko?ids=raptoreum&vs_currencies=eur".into(),
        200,
        "application/json",
        br#"{"raptoreum":{"eur":0.45}}"#.to_vec(),
        2,
        Cl::Actual,
    )]);
    let c = ServiceClient::with_endpoints(
        None,
        ServicesSettings {
            fiat_currency: "eur".into(),
            ..Default::default()
        },
        mock_endpoints(&m.base),
    )
    .unwrap();
    assert!(c.price().await.is_none(), "500/500 → None, no panic");
    let p = c.price().await.expect("retry after the failure");
    assert_eq!(p.price, 0.45);
    assert_eq!(p.currency, "eur");
    assert_eq!(m.hit("/coingecko?ids=raptoreum&vs_currencies=eur"), 3);
}

// ---------------------------------------------------------------------------
// decision 2: update check (GitHub Releases, once per local day)

const GITHUB_BODY: &[u8] =
    br#"{"tag_name":"v0.9.1","html_url":"https://github.com/Vibin6up/raptor-lite/releases/tag/v0.9.1"}"#;

#[tokio::test]
async fn update_info_caches_once_per_day_and_flags_newer() {
    let m = start_router(vec![(
        "/github".into(),
        200,
        "application/json",
        GITHUB_BODY.to_vec(),
        0,
        Cl::Actual,
    )]);
    let c =
        ServiceClient::with_endpoints(None, ServicesSettings::default(), mock_endpoints(&m.base))
            .unwrap();
    let u1 = c.update_info("0.9.0").await.expect("release found");
    assert_eq!(u1.tag, "v0.9.1");
    assert_eq!(
        u1.url,
        "https://github.com/Vibin6up/raptor-lite/releases/tag/v0.9.1"
    );
    assert!(u1.newer, "v0.9.1 is newer than the 0.9.0 build");
    // Within the 24 h window: the second call (even for another build
    // version) serves the recorded result without touching the network.
    let u2 = c.update_info("99.0.0").await.expect("cached entry");
    assert_eq!(u2.tag, "v0.9.1");
    assert_eq!(m.hit("/github"), 1, "at most once per local day");
}

#[tokio::test]
async fn update_info_off_and_failure() {
    // Toggle off: None without a request.
    let m = start_router(vec![]);
    let off = ServiceClient::with_endpoints(
        None,
        ServicesSettings {
            update_check: false,
            ..Default::default()
        },
        mock_endpoints(&m.base),
    )
    .unwrap();
    assert!(off.update_info("0.9.0").await.is_none());
    assert_eq!(m.hits.len(), 0);

    // A failed check is recorded as the day's result: the second call does
    // not retry (one attempt per local day).
    let m2 = start_router(vec![(
        "/github".into(),
        500,
        "application/json",
        Vec::new(),
        usize::MAX,
        Cl::Actual,
    )]);
    let flaky =
        ServiceClient::with_endpoints(None, ServicesSettings::default(), mock_endpoints(&m2.base))
            .unwrap();
    assert!(flaky.update_info("0.9.0").await.is_none(), "500/500 → None");
    assert!(
        flaky.update_info("0.9.0").await.is_none(),
        "recorded failure serves the day"
    );
    assert_eq!(
        m2.hit("/github"),
        2,
        "exactly one check that day (one retry within it)"
    );
}

// ---------------------------------------------------------------------------
// R note 2 (P4-B4-F1): the raw-body forms use the configured endpoints too
// (`self.endpoints`, like `price()`/`update_info()`), so the `Endpoints`
// test seam is real — a `with_endpoints` mock is hit, not the hard-coded const.

#[tokio::test]
async fn fiat_price_goes_through_the_configured_endpoint() {
    // If `fiat_price` still used the hard-coded `COINGECKO_SIMPLE_PRICE`, the
    // mock below would never be contacted (no network in tests) and this
    // would error or hang; instead the request lands on the seam endpoint.
    let m = start_router(vec![(
        "/coingecko?ids=btc&vs_currencies=usd".into(),
        200,
        "application/json",
        br#"{"btc":{"usd":12345}}"#.to_vec(),
        0,
        Cl::Actual,
    )]);
    let c =
        ServiceClient::with_endpoints(None, ServicesSettings::default(), mock_endpoints(&m.base))
            .unwrap();
    let body = c.fiat_price("btc").await.expect("fiat_price hits the mock");
    assert_eq!(body, r#"{"btc":{"usd":12345}}"#);
    assert_eq!(
        m.hit("/coingecko?ids=btc&vs_currencies=usd"),
        1,
        "the request went to `self.endpoints.coingecko_simple_price`, not the const"
    );
}

#[tokio::test]
async fn update_check_goes_through_the_configured_endpoint() {
    // Same seam for the GitHub latest-release fetch: `update_check` reads
    // `self.endpoints.github_releases_latest`, so the mock endpoint is hit.
    let m = start_router(vec![(
        "/github".into(),
        200,
        "application/json",
        GITHUB_BODY.to_vec(),
        0,
        Cl::Actual,
    )]);
    let c =
        ServiceClient::with_endpoints(None, ServicesSettings::default(), mock_endpoints(&m.base))
            .unwrap();
    let body = c.update_check().await.expect("update_check hits the mock");
    assert_eq!(body, std::str::from_utf8(GITHUB_BODY).unwrap());
    assert_eq!(
        m.hit("/github"),
        1,
        "the request went to `self.endpoints.github_releases_latest`, not the const"
    );
}

// ---------------------------------------------------------------------------
// decision 3: IPFS preview validation (magic bytes, caps, headers)

#[tokio::test]
async fn fetch_preview_reads_format_and_dimensions_from_headers() {
    let png = png_header(100, 200);
    let jpg = jpeg_header(640, 480);
    let gif = gif_header(32, 32);
    let wp = webp_vp8x_header(300, 400);
    let m = start_router(vec![
        ("/png".into(), 200, "image/png", png.clone(), 0, Cl::Actual),
        ("/jpg".into(), 200, "image/jpeg", jpg.clone(), 0, Cl::Actual),
        ("/gif".into(), 200, "image/gif", gif.clone(), 0, Cl::Actual),
        ("/wp".into(), 200, "image/webp", wp.clone(), 0, Cl::Actual),
    ]);
    let c = ServiceClient::with_endpoints(
        None,
        ServicesSettings {
            ipfs_gateway: m.base.clone(),
            ipfs_previews: IpfsPreviews::On,
            ..Default::default()
        },
        mock_endpoints(&m.base),
    )
    .unwrap();
    let img = c.fetch_preview("png").await.unwrap();
    assert_eq!(
        (img.format, img.width, img.height),
        (ImageFormat::Png, 100, 200)
    );
    assert_eq!(img.bytes, png);
    let img = c.fetch_preview("jpg").await.unwrap();
    assert_eq!(
        (img.format, img.width, img.height),
        (ImageFormat::Jpeg, 640, 480)
    );
    let img = c.fetch_preview("gif").await.unwrap();
    assert_eq!(
        (img.format, img.width, img.height),
        (ImageFormat::Gif, 32, 32)
    );
    let img = c.fetch_preview("wp").await.unwrap();
    assert_eq!(
        (img.format, img.width, img.height),
        (ImageFormat::Webp, 300, 400)
    );
}

#[tokio::test]
async fn fetch_preview_refuses_oversize_declared_early() {
    // A declared 3 MiB is refused before a body byte is read — even though
    // the actual body is tiny (a lying header still stops the download).
    let m = start_router(vec![(
        "/big".into(),
        200,
        "image/jpeg",
        vec![0xFF, 0xD8, 0xFF, 0xE0],
        0,
        Cl::Declared(3 * MAX_PREVIEW_BYTES),
    )]);
    let c = ServiceClient::with_endpoints(
        None,
        ServicesSettings {
            ipfs_gateway: m.base.clone(),
            ipfs_previews: IpfsPreviews::On,
            ..Default::default()
        },
        mock_endpoints(&m.base),
    )
    .unwrap();
    assert!(matches!(
        c.fetch_preview("big").await,
        Err(ServiceError::ImageTooLarge(n)) if n == 3 * MAX_PREVIEW_BYTES
    ));
    assert_eq!(m.hit("/big"), 1);
}

#[tokio::test]
async fn fetch_preview_refuses_oversize_by_capped_read() {
    // No Content-Length header: the capped read itself stops a >2 MiB body.
    let body = vec![0xABu8; MAX_PREVIEW_BYTES + 1000];
    let m = start_router(vec![(
        "/stream".into(),
        200,
        "application/octet-stream",
        body.clone(),
        0,
        Cl::Omit,
    )]);
    let c = ServiceClient::with_endpoints(
        None,
        ServicesSettings {
            ipfs_gateway: m.base.clone(),
            ipfs_previews: IpfsPreviews::On,
            ..Default::default()
        },
        mock_endpoints(&m.base),
    )
    .unwrap();
    assert!(matches!(
        c.fetch_preview("stream").await,
        Err(ServiceError::ImageTooLarge(_))
    ));
}

#[tokio::test]
async fn fetch_preview_never_serves_svg_or_html() {
    let svg = b"<?xml version=\"1.0\"?><svg xmlns=\"http://www.w3.org/2000/svg\"><rect/></svg>";
    let html = b"<!DOCTYPE html><html><body><script>alert(1)</script></body></html>";
    let m = start_router(vec![
        (
            "/svg".into(),
            200,
            "image/svg+xml",
            svg.to_vec(),
            0,
            Cl::Actual,
        ),
        (
            "/html".into(),
            200,
            "text/html",
            html.to_vec(),
            0,
            Cl::Actual,
        ),
    ]);
    let c = ServiceClient::with_endpoints(
        None,
        ServicesSettings {
            ipfs_gateway: m.base.clone(),
            ipfs_previews: IpfsPreviews::On,
            ..Default::default()
        },
        mock_endpoints(&m.base),
    )
    .unwrap();
    for cid in ["svg", "html"] {
        assert!(
            matches!(
                c.fetch_preview(cid).await,
                Err(ServiceError::NotARasterImage(_))
            ),
            "`{cid}` must be refused (raster formats only)"
        );
    }
}

#[tokio::test]
async fn fetch_preview_refuses_overdimension_headers() {
    let wide = png_header(4000, 10);
    let tall = jpeg_header(10, 3000);
    let m = start_router(vec![
        ("/wide".into(), 200, "image/png", wide, 0, Cl::Actual),
        ("/tall".into(), 200, "image/jpeg", tall, 0, Cl::Actual),
    ]);
    let c = ServiceClient::with_endpoints(
        None,
        ServicesSettings {
            ipfs_gateway: m.base.clone(),
            ipfs_previews: IpfsPreviews::On,
            ..Default::default()
        },
        mock_endpoints(&m.base),
    )
    .unwrap();
    assert!(matches!(
        c.fetch_preview("wide").await,
        Err(ServiceError::ImageTooBig {
            width: 4000,
            height: 10
        })
    ));
    assert!(matches!(
        c.fetch_preview("tall").await,
        Err(ServiceError::ImageTooBig {
            width: 10,
            height: 3000
        })
    ));
}

// ---------------------------------------------------------------------------
// pure functions: CID parsing, release comparison, date key

#[test]
fn cid_parse_accepts_v0_and_v1_and_refuses_bogus() {
    // The card's live-check vector (the owner's RAPTOR_LITE JPEG, CIDv0).
    let v0 = "QmWkhq4xH9FTbsHep79f61AVhJE6SNgQ2ovrhxCNxzq5BP";
    let c = Cid::parse(v0).expect("CIDv0 parses");
    assert_eq!(c.as_str(), v0);
    // CIDv1 (base32, sha2-256 multihash): lowercase and uppercase forms.
    let v1 = "baejcal3y67gxk77okkf2vbjpdidebua7jxrf4duth2phdsbuybl5cbyu";
    assert_eq!(Cid::parse(v1).unwrap().as_str(), v1);
    let v1_up = "BAEJCAL3Y67GXK77OKKF2VBJPDIDEBUA7JXRF4DUTH2PHDSBUYBL5CBYU";
    assert_eq!(Cid::parse(v1_up).unwrap().as_str(), v1_up);
    // Refusals: bad base58 char, wrong multihash shape, not a CID.
    assert!(Cid::parse("Qm0OIl").is_err(), "base58 has no 0/O/I/l");
    assert!(Cid::parse("not-a-cid").is_err());
    assert!(Cid::parse("").is_err());
    // A "Qm" string whose base58 payload is not a 0x12 0x20 multihash.
    assert!(Cid::parse("Qm11111111111111111111111111111111111111111").is_err());
}

#[test]
fn release_is_newer_matrix() {
    assert!(release_is_newer("v0.9.1", "0.9.0"));
    assert!(release_is_newer("v1.0.0", "0.9.10"));
    assert!(release_is_newer("v2.0", "1.9.9"));
    assert!(
        !release_is_newer("v0.9.0", "0.9.0"),
        "same version is not newer"
    );
    assert!(!release_is_newer("v0.8.0", "0.9.0"));
    assert!(
        release_is_newer("v1.0.0", "1.0.0-rc1"),
        "a release is newer than its own pre-release"
    );
    assert!(release_is_newer("v1.0.1", "1.0.0-rc1"));

    // Semantic-version precedence (finding 037): pre-releases.
    assert!(
        !release_is_newer("v1.0.0-rc.1", "1.0.0-rc.1"),
        "same rc: up to date"
    );
    assert!(
        release_is_newer("v1.0.0", "1.0.0-rc.1"),
        "1.0.0 is newer than 1.0.0-rc.1"
    );
    assert!(release_is_newer("v1.0.0-rc.2", "1.0.0-rc.1"));
    assert!(
        release_is_newer("v1.0.0-rc.10", "1.0.0-rc.9"),
        "numeric identifiers compare numerically"
    );
    assert!(
        !release_is_newer("v1.0.0-rc.1", "1.0.0"),
        "a pre-release is older than the release"
    );
    assert!(!release_is_newer("vjunk", "1.0.0"), "an unparsable tag");
    // Identifier rules: numeric below alphanumeric, shorter prefix lower,
    // build metadata ignored.
    assert!(release_is_newer("v1.0.0-rc", "1.0.0-1"));
    assert!(release_is_newer("v1.0.0-rc.1.1", "1.0.0-rc.1"));
    assert!(!release_is_newer("v1.0.0+abc", "1.0.0+def"));
    assert!(release_is_newer("V1.0.0-beta", "1.0.0-alpha.9"));
}

#[test]
fn detect_format_and_dimensions_cover_the_four_rasters() {
    assert_eq!(detect_format(&png_header(1, 1)), Some(ImageFormat::Png));
    assert_eq!(detect_format(&jpeg_header(1, 1)), Some(ImageFormat::Jpeg));
    assert_eq!(detect_format(&gif_header(1, 1)), Some(ImageFormat::Gif));
    assert_eq!(
        detect_format(&webp_vp8x_header(2, 2)),
        Some(ImageFormat::Webp)
    );
    assert_eq!(detect_format(b"<svg></svg>"), None, "SVG is not a raster");
    assert_eq!(detect_format(b"hello world"), None);
    assert_eq!(
        image_dimensions(ImageFormat::Png, &png_header(100, 200)),
        Some((100, 200))
    );
    assert_eq!(
        image_dimensions(ImageFormat::Png, b"\x89PNG\r\n\x1a\n"),
        None,
        "truncated PNG has no IHDR"
    );
    assert_eq!(
        image_dimensions(ImageFormat::Jpeg, &jpeg_header(640, 480)),
        Some((640, 480))
    );
    assert_eq!(
        image_dimensions(ImageFormat::Gif, &gif_header(32, 32)),
        Some((32, 32))
    );
    assert_eq!(
        image_dimensions(ImageFormat::Webp, &webp_vp8x_header(300, 400)),
        Some((300, 400))
    );
}

// ---------------------------------------------------------------------------
// P4-B4-R: image headers never panic on short data (every read is
// bounds-checked; a short/inconsistent header is a graceful `None`).

#[test]
fn truncated_prefixes_of_valid_headers_never_panic() {
    // Feed EVERY truncated prefix (length 0..=full) of a valid header; each
    // must give a well-defined Option and never panic. This is the regression
    // net for the 6-byte-JPEG out-of-range read in the SOFn branch.
    let cases: [(ImageFormat, Vec<u8>, u32, u32); 4] = [
        (ImageFormat::Png, png_header(100, 200), 100, 200),
        (ImageFormat::Jpeg, jpeg_header(640, 480), 640, 480),
        (ImageFormat::Gif, gif_header(32, 32), 32, 32),
        (ImageFormat::Webp, webp_vp8x_header(300, 400), 300, 400),
    ];
    for (format, header, w, h) in cases {
        for n in 0..=header.len() {
            let prefix = &header[..n];
            // Both reads must not panic on any prefix length.
            let detected = detect_format(prefix);
            let dims = image_dimensions(format, prefix);
            if n == header.len() {
                assert_eq!(detected, Some(format), "full {format:?} header detects");
                assert_eq!(
                    dims,
                    Some((w, h)),
                    "full {format:?} header carries its dimensions"
                );
            } else if n == 0 {
                assert!(detected.is_none(), "empty body is not a raster");
                assert!(dims.is_none(), "empty body has no dimensions");
            }
        }
    }
}

#[tokio::test]
async fn b4_r_six_byte_jpeg_is_a_graceful_error() {
    // P4-B4-R's exact repro: a 6-byte body `FF D8 FF C0 00 00`. The SOFn branch
    // used to read `bytes[pos+5..pos+9]` out of range and PANIC; now the read is
    // bounds-checked and yields `None` → a graceful `NotARasterImage`.
    let body = [0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x00];
    // Pure functions: detected as JPEG (magic `FF D8 FF`) but no dimensions.
    assert_eq!(detect_format(&body), Some(ImageFormat::Jpeg));
    assert_eq!(
        image_dimensions(ImageFormat::Jpeg, &body),
        None,
        "a truncated SOFn is None, never a panic"
    );
    // The wallet-facing preview fetch is a graceful error, not a crash.
    let m = start_router(vec![(
        "/jpg".into(),
        200,
        "image/jpeg",
        body.to_vec(),
        0,
        Cl::Actual,
    )]);
    let c = ServiceClient::with_endpoints(
        None,
        ServicesSettings {
            ipfs_gateway: m.base.clone(),
            ipfs_previews: IpfsPreviews::On,
            ..Default::default()
        },
        mock_endpoints(&m.base),
    )
    .unwrap();
    let err = c.fetch_preview("jpg").await.unwrap_err();
    assert!(
        matches!(err, ServiceError::NotARasterImage(_)),
        "got {err:?}"
    );
}

#[tokio::test]
async fn jpeg_segment_length_past_the_end_is_a_graceful_error() {
    // A JPEG whose (non-SOFn) segment declares a length that runs past the end
    // of the body: the walker skips it (jumping past the buffer) and reports
    // `None` — a short/inconsistent header, never a panic.
    let mut v = vec![0xFF, 0xD8]; // SOI
    v.extend_from_slice(&[0xFF, 0xE0]); // APP0 marker
    v.extend_from_slice(&0x7FFFu16.to_be_bytes()); // length runs past EOF
    v.extend_from_slice(&[0u8; 4]); // a few payload bytes, then the end
    assert_eq!(detect_format(&v), Some(ImageFormat::Jpeg));
    assert_eq!(
        image_dimensions(ImageFormat::Jpeg, &v),
        None,
        "a segment length past the end is None, never a panic"
    );
    let m = start_router(vec![("/jpg".into(), 200, "image/jpeg", v, 0, Cl::Actual)]);
    let c = ServiceClient::with_endpoints(
        None,
        ServicesSettings {
            ipfs_gateway: m.base.clone(),
            ipfs_previews: IpfsPreviews::On,
            ..Default::default()
        },
        mock_endpoints(&m.base),
    )
    .unwrap();
    let err = c.fetch_preview("jpg").await.unwrap_err();
    assert!(
        matches!(err, ServiceError::NotARasterImage(_)),
        "got {err:?}"
    );
}

#[tokio::test]
async fn every_format_a_magic_only_header_is_a_graceful_not_raster_error() {
    // P4-B4-R, for every accepted format: a body carrying the magic bytes but
    // too short to hold dimensions is a graceful `Err(NotARasterImage)` at the
    // public API — never a panic.
    let png = png_header(1, 1);
    let gif = gif_header(1, 1);
    let wp = webp_vp8x_header(1, 1);
    let cases: [(&str, ImageFormat, Vec<u8>); 4] = [
        ("/short/png", ImageFormat::Png, png[..8].to_vec()),
        (
            "/short/jpg",
            ImageFormat::Jpeg,
            vec![0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x00],
        ),
        ("/short/gif", ImageFormat::Gif, gif[..6].to_vec()),
        ("/short/wp", ImageFormat::Webp, wp[..12].to_vec()),
    ];
    let routes = cases
        .iter()
        .map(|(p, _f, b)| {
            (
                p.to_string(),
                200u16,
                "image/octet-stream",
                b.clone(),
                0usize,
                Cl::Actual,
            )
        })
        .collect();
    let m = start_router(routes);
    let c = ServiceClient::with_endpoints(
        None,
        ServicesSettings {
            ipfs_gateway: m.base.clone(),
            ipfs_previews: IpfsPreviews::On,
            ..Default::default()
        },
        mock_endpoints(&m.base),
    )
    .unwrap();
    for (path, format, _body) in cases {
        let cid = path.trim_start_matches('/');
        let err = c.fetch_preview(cid).await.unwrap_err();
        assert!(
            matches!(err, ServiceError::NotARasterImage(_)),
            "{format:?}: a magic-only header must be Err(NotARasterImage), got {err:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// P4F-9: body size caps, currency validation, release-URL hygiene, 429 backoff
// ---------------------------------------------------------------------------

/// A mock whose first `n429` answers are 429 and the rest 200 with a `{}`
/// body; hit count recorded (P4F-9: back off on a rate limit before the
/// one retry, then go on).
struct RateMock {
    base: String,
    hits: Arc<AtomicUsize>,
}

fn start_rate_limit_mock(n429: usize) -> RateMock {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let h = hits.clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            // Read the request head (a tiny GET).
            let mut buf: Vec<u8> = Vec::new();
            let mut chunk = [0u8; 512];
            while buf.len() < 8192 && !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    Err(_) => break,
                }
            }
            let n = h.fetch_add(1, Ordering::SeqCst);
            let (status, reason, body) = if n < n429 {
                (429, "Too Many Requests", "rate limited")
            } else {
                (200, "OK", "{}")
            };
            let resp = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            if stream.write_all(resp.as_bytes()).is_err() {
                continue;
            }
            let _ = stream.flush();
        }
    });
    RateMock {
        base: format!("http://{addr}"),
        hits,
    }
}

#[tokio::test]
async fn price_and_release_bodies_capped_at_64_kib() {
    // P4F-9: `resp.text()` used to buffer the whole body — a compromised
    // endpoint or CDN cache could allocate unbounded memory. The capped
    // read refuses once the body crosses 64 KiB (the price/release JSON
    // cap), so memory stays bounded by the cap plus one chunk.
    let big = vec![b'a'; MAX_SERVICE_JSON_BODY + 1];
    let m = start_router(vec![
        (
            "/coingecko?ids=raptoreum&vs_currencies=usd".into(),
            200,
            "application/json",
            big.clone(),
            0,
            Cl::Omit,
        ),
        ("/github".into(), 200, "application/json", big, 0, Cl::Omit),
    ]);
    let svc =
        ServiceClient::with_endpoints(None, Default::default(), mock_endpoints(&m.base)).unwrap();
    let e = svc
        .fiat_price("raptoreum")
        .await
        .expect_err("over-cap price body refused");
    assert!(
        matches!(&e, ServiceError::BodyTooLarge { cap, .. } if *cap == MAX_SERVICE_JSON_BODY),
        "{e:?}"
    );
    let e = svc
        .update_check()
        .await
        .expect_err("over-cap release body refused");
    assert!(
        matches!(&e, ServiceError::BodyTooLarge { cap, .. } if *cap == MAX_SERVICE_JSON_BODY),
        "{e:?}"
    );
}

#[tokio::test]
async fn explorer_style_body_capped_at_256_kib_and_lies_refused_early() {
    // P4F-9: a URL that is not one of the two service endpoints (the
    // user-configured explorer rung) gets the 256 KiB cap — both as a
    // lying declaration (refused before a single body byte) and as an
    // actual over-cap body (refused by the capped read).
    let big = vec![b'x'; MAX_EXPLORER_BODY + 1];
    let m = start_router(vec![
        (
            "/api/asset".into(),
            200,
            "application/json",
            big,
            0,
            Cl::Omit,
        ),
        (
            "/api/asset-big".into(),
            200,
            "application/json",
            b"{}".to_vec(),
            0,
            Cl::Declared(300 * 1024),
        ),
    ]);
    let svc =
        ServiceClient::with_endpoints(None, Default::default(), mock_endpoints(&m.base)).unwrap();
    let e = svc
        .fetch_text(&format!("{}/api/asset", m.base))
        .await
        .expect_err("capped read refuses the over-cap body");
    assert!(
        matches!(&e, ServiceError::BodyTooLarge { cap, .. } if *cap == MAX_EXPLORER_BODY),
        "{e:?}"
    );
    let e = svc
        .fetch_text(&format!("{}/api/asset-big", m.base))
        .await
        .expect_err("declared size above the cap refused early");
    assert!(
        matches!(&e, ServiceError::BodyTooLarge { got, cap }
            if *got == 300 * 1024 && *cap == MAX_EXPLORER_BODY),
        "{e:?}"
    );
}

#[test]
fn fiat_currency_must_be_three_lowercase_letters() {
    // P4F-9: the persisted currency is interpolated into the CoinGecko
    // URL, so it is validated against `^[a-z]{3}$` before use — a value
    // such as `usd&x_cg=1` or one with spaces would change the request
    // the server sees.
    assert!(valid_fiat_currency("usd"));
    assert!(valid_fiat_currency("eur"));
    assert!(!valid_fiat_currency(""), "empty");
    assert!(!valid_fiat_currency("USD"), "uppercase");
    assert!(!valid_fiat_currency("usdc"), "four letters");
    assert!(!valid_fiat_currency("us d"), "space");
    assert!(!valid_fiat_currency("usd&x=1"), "query injection");
    assert!(!valid_fiat_currency("u$1"), "symbol");
    assert!(!valid_fiat_currency("üß€"), "non-ASCII");
}

#[tokio::test]
async fn bad_currency_refused_before_the_request() {
    // The bad currency stops the client before any request goes out —
    // the mock would answer if one did (so the hit count proves absence).
    let m = start_router(vec![(
        "/coingecko?ids=raptoreum&vs_currencies=usd&x_cg=1".into(),
        200,
        "application/json",
        br#"{"raptoreum":{"usd":1.5}}"#.to_vec(),
        0,
        Cl::Actual,
    )]);
    let s = ServicesSettings {
        fiat_currency: "usd&x_cg=1".into(),
        ..Default::default()
    };
    let svc = ServiceClient::with_endpoints(None, s, mock_endpoints(&m.base)).unwrap();
    let e = svc
        .fiat_price("raptoreum")
        .await
        .expect_err("bad currency refused");
    assert!(matches!(e, ServiceError::BadCurrency(_)), "{e:?}");
    assert_eq!(
        m.hit("/coingecko?ids=raptoreum&vs_currencies=usd&x_cg=1"),
        0,
        "no request goes out for a bad currency"
    );
    assert!(
        svc.price().await.is_none(),
        "price() bails without a request"
    );
    assert_eq!(
        m.hit("/coingecko?ids=raptoreum&vs_currencies=usd&x_cg=1"),
        0
    );
}

#[test]
fn release_url_must_point_at_the_verified_repo() {
    // P4F-9: a spoofed `html_url` must not steer the wallet's
    // release-notes link anywhere but the verified repo's release pages.
    assert!(is_release_page_url(
        "https://github.com/Vibin6up/raptor-lite/releases/tag/v1.2.3"
    ));
    assert!(
        !is_release_page_url("https://github.com/Vibin6up/raptor-lite/releases"),
        "no release behind the prefix"
    );
    assert!(
        !is_release_page_url(RELEASE_PAGE_PREFIX),
        "the prefix itself is not a release page"
    );
    assert!(
        !is_release_page_url("https://github.com/other/repo/releases/tag/v1"),
        "foreign repo"
    );
    assert!(
        !is_release_page_url("http://github.com/Vibin6up/raptor-lite/releases/tag/v1"),
        "not https"
    );
    assert!(
        !is_release_page_url("https://evil.example/"),
        "the finding's evil.example"
    );
}

#[tokio::test]
async fn foreign_html_url_is_refused_and_verified_url_passes() {
    fn release_body(tag: &str, url: &str) -> Vec<u8> {
        format!("{{\"tag_name\":\"{tag}\",\"html_url\":\"{url}\"}}").into_bytes()
    }
    // Spoofed `html_url`: the check fails (recorded as the day's attempt),
    // the URL never reaches the UI.
    let evil = start_router(vec![(
        "/github".into(),
        200,
        "application/json",
        release_body("v9.9.9", "https://evil.example/steal"),
        0,
        Cl::Actual,
    )]);
    let sev = ServiceClient::with_endpoints(None, Default::default(), mock_endpoints(&evil.base))
        .unwrap();
    assert!(
        sev.update_info("0.9.0").await.is_none(),
        "spoofed html_url refused"
    );

    // Verified `html_url`: passes and flags the newer release.
    let ok = start_router(vec![(
        "/github".into(),
        200,
        "application/json",
        release_body(
            "v9.9.9",
            "https://github.com/Vibin6up/raptor-lite/releases/tag/v9.9.9",
        ),
        0,
        Cl::Actual,
    )]);
    let sok =
        ServiceClient::with_endpoints(None, Default::default(), mock_endpoints(&ok.base)).unwrap();
    let u = sok
        .update_info("0.9.0")
        .await
        .expect("verified release passes");
    assert_eq!(u.tag, "v9.9.9");
    assert_eq!(
        u.url,
        "https://github.com/Vibin6up/raptor-lite/releases/tag/v9.9.9"
    );
    assert!(u.newer, "v9.9.9 is newer than the 0.9.0 build");
}

#[test]
fn release_is_newer_against_the_placeholder_build() {
    // P4F-9 (finding 027.3, recorded for the first-release card): the
    // verdict compares against the build's own CARGO_PKG_VERSION; while
    // the workspace is still at 0.0.0 every published release reads as
    // newer.
    assert!(
        release_is_newer("v1.2.0", "0.0.0"),
        "any release is newer than the placeholder build"
    );
    assert!(release_is_newer("v0.0.1", "0.0.0"));
    assert!(
        !release_is_newer("v0.0.0", "0.0.0"),
        "placeholder vs placeholder is not newer"
    );
    assert!(!release_is_newer("v0.0.0", "1.0.0"), "older than the build");
}

#[tokio::test]
async fn a_429_answer_backs_off_before_the_one_retry() {
    // P4F-9: a rate-limited answer is met with a short backoff before
    // the one retry — the request recovers, and the pause is real.
    let m = start_rate_limit_mock(1);
    let svc =
        ServiceClient::with_endpoints(None, Default::default(), mock_endpoints(&m.base)).unwrap();
    let t0 = Instant::now();
    let body = svc
        .fiat_price("raptoreum")
        .await
        .expect("recovers after the backoff");
    let elapsed = t0.elapsed();
    assert_eq!(body, "{}", "the second answer is served");
    assert_eq!(m.hits.load(Ordering::SeqCst), 2, "exactly one retry");
    assert!(
        elapsed >= Duration::from_millis(200),
        "backed off before retrying (elapsed {elapsed:?})"
    );
}

#[tokio::test]
async fn a_persistent_429_reports_the_status_after_two_attempts() {
    // The backoff does not turn the one retry into a loop: a limiter
    // that keeps answering 429 fails after the two attempts with the
    // status, like any other retryable error.
    let m = start_rate_limit_mock(usize::MAX);
    let svc =
        ServiceClient::with_endpoints(None, Default::default(), mock_endpoints(&m.base)).unwrap();
    let e = svc
        .fiat_price("raptoreum")
        .await
        .expect_err("429 twice is a failure");
    assert!(
        matches!(
            e,
            ServiceError::HttpStatus(reqwest::StatusCode::TOO_MANY_REQUESTS)
        ),
        "{e:?}"
    );
    assert_eq!(m.hits.load(Ordering::SeqCst), 2, "still exactly one retry");
}

/// P6-W15: the repo moved from `inodezRW` to `Vibin6up` on 11-22. The old
/// name can be registered again by anyone, so its release pages are refused.
#[test]
fn release_pages_follow_the_rename_and_refuse_the_old_owner() {
    assert!(is_release_page_url(
        "https://github.com/Vibin6up/raptor-lite/releases/tag/v1.0.0"
    ));
    assert!(!is_release_page_url(
        "https://github.com/inodezRW/raptor-lite/releases/tag/v1.0.0"
    ));
}
