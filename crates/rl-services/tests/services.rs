//! P4-B4-1 acceptance for `rl-services` (PLAN §6.10): one SOCKS5-aware
//! client, per-service toggles, zero network — every request goes to a
//! local mock HTTP server on 127.0.0.1 (an ephemeral port per server).

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use rl_services::{IpfsPreviews, Service, ServiceClient, ServiceError, ServicesSettings};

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
    // (first open asks, Michael 11-02).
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
