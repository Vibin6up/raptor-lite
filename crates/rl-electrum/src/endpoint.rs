//! Where an ElectrumX server listens, and how to reach it.

/// How the socket to the server is built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportKind {
    /// Plain TCP (an ElectrumX port without TLS, e.g. 50001).
    Tcp,
    /// TLS (e.g. 50002). No public CA is consulted — every fact is proven
    /// (A1-2) — but the leaf's key is pinned per server when the caller
    /// passes a [`crate::TlsPins`] policy (P6-V31, trust on first use); the
    /// whole certificate's SHA-256 is recorded in
    /// [`crate::ServerInfo::cert_fingerprint`].
    Tls,
    /// Plain TCP through a SOCKS5 proxy (DNS resolves on the proxy side).
    /// Carries no certificate, so nothing is pinned (as plain [`Self::Tcp`]).
    Socks5Tcp,
    /// TLS through a SOCKS5 proxy (pinned like [`Self::Tls`]).
    Socks5Tls,
}

impl TransportKind {
    /// Whether the socket carries TLS (fingerprint present in
    /// [`crate::ServerInfo`]).
    #[must_use]
    pub fn is_tls(self) -> bool {
        matches!(self, Self::Tls | Self::Socks5Tls)
    }
}

/// A SOCKS5 proxy address (the host:port part of `CoreConfig.socks5`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProxyAddr {
    /// Proxy host name or IP literal.
    pub host: String,
    /// Proxy TCP port.
    pub port: u16,
}

/// A server endpoint: the target plus the route to it.
///
/// The plain forms connect straight to `host:port`; the `Socks5` forms
/// tunnel through a proxy and hand the *target* hostname to the proxy
/// (SOCKS5 ATYP 3), so DNS never resolves on the client side — the same
/// shape `rl-p2p` uses for peer connections.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Endpoint {
    /// Plain TCP to `host:port` (e.g. `x1.raptoreum.com:50001`).
    Tcp {
        /// Server host name or IP literal.
        host: String,
        /// Server TCP port.
        port: u16,
    },
    /// TLS to `host:port` (e.g. `x1.raptoreum.com:50002`).
    Tls {
        /// Server host name or IP literal.
        host: String,
        /// Server TLS port.
        port: u16,
    },
    /// Plain TCP through a SOCKS5 proxy.
    Socks5 {
        /// Proxy host name or IP literal.
        proxy_host: String,
        /// Proxy TCP port.
        proxy_port: u16,
        /// Server host name (passed to the proxy for resolution).
        host: String,
        /// Server TCP port.
        port: u16,
    },
    /// TLS through a SOCKS5 proxy.
    Socks5Tls {
        /// Proxy host name or IP literal.
        proxy_host: String,
        /// Proxy TCP port.
        proxy_port: u16,
        /// Server host name (passed to the proxy for resolution).
        host: String,
        /// Server TLS port.
        port: u16,
    },
}

impl Endpoint {
    /// A plain-TCP endpoint (the 50001 family).
    #[must_use]
    pub fn tcp(host: impl Into<String>, port: u16) -> Self {
        Self::Tcp {
            host: host.into(),
            port,
        }
    }

    /// A TLS endpoint (the 50002 family).
    #[must_use]
    pub fn tls(host: impl Into<String>, port: u16) -> Self {
        Self::Tls {
            host: host.into(),
            port,
        }
    }

    /// A plain-TCP endpoint routed through a SOCKS5 proxy. The *target*
    /// hostname is sent to the proxy (ATYP 3 — domain name), so DNS
    /// resolves on the proxy side, never on the client.
    #[must_use]
    pub fn socks5_tcp(proxy: &ProxyAddr, host: impl Into<String>, port: u16) -> Self {
        Self::Socks5 {
            proxy_host: proxy.host.clone(),
            proxy_port: proxy.port,
            host: host.into(),
            port,
        }
    }

    /// A TLS endpoint routed through a SOCKS5 proxy (target hostname
    /// resolves on the proxy side, as in [`Self::socks5_tcp`]).
    #[must_use]
    pub fn socks5_tls(proxy: &ProxyAddr, host: impl Into<String>, port: u16) -> Self {
        Self::Socks5Tls {
            proxy_host: proxy.host.clone(),
            proxy_port: proxy.port,
            host: host.into(),
            port,
        }
    }

    /// The target server's host name (both plain and proxied forms).
    #[must_use]
    pub fn host(&self) -> &str {
        match self {
            Self::Tcp { host, .. }
            | Self::Tls { host, .. }
            | Self::Socks5 { host, .. }
            | Self::Socks5Tls { host, .. } => host,
        }
    }

    /// The target server's port.
    #[must_use]
    pub fn port(&self) -> u16 {
        match self {
            Self::Tcp { port, .. }
            | Self::Tls { port, .. }
            | Self::Socks5 { port, .. }
            | Self::Socks5Tls { port, .. } => *port,
        }
    }

    /// How this endpoint's socket is built.
    #[must_use]
    pub fn transport(&self) -> TransportKind {
        match self {
            Self::Tcp { .. } => TransportKind::Tcp,
            Self::Tls { .. } => TransportKind::Tls,
            Self::Socks5 { .. } => TransportKind::Socks5Tcp,
            Self::Socks5Tls { .. } => TransportKind::Socks5Tls,
        }
    }

    /// Parse a `socks5://host:port` proxy URL (the shape of
    /// `CoreConfig.socks5`) into a [`ProxyAddr`]. Any other scheme, a
    /// missing port, or a bad port is rejected.
    ///
    /// P5-FX-005 (the owner's D4): `socks5h://` is an **alias** of
    /// `socks5://` — both mean the proxy resolves names (SOCKS5 ATYP 3),
    /// which the P2P side already does (its targets go to the proxy as
    /// names), so the alias carries no extra behaviour here.
    pub fn parse_socks5_url(url: &str) -> Result<ProxyAddr, String> {
        let rest = url
            .strip_prefix("socks5://")
            .or_else(|| url.strip_prefix("socks5h://"))
            .ok_or_else(|| format!("proxy URL `{url}` is not a socks5:// URL"))?;
        let (host, port) = parse_host_port(rest)?;
        Ok(ProxyAddr { host, port })
    }

    /// Parse a curated server entry `host:port` (a
    /// `CoreConfig.electrum_servers` value once a port is attached) into a
    /// plain TCP endpoint.
    pub fn parse_tcp(input: &str) -> Result<Self, String> {
        let (host, port) = parse_host_port(input)?;
        Ok(Self::tcp(host, port))
    }
}

/// Parse `host:port`; the host must be non-empty and the port a
/// non-zero `u16` (the GUI field that used to carry its own copy
/// rejected port 0; the one validator keeps that strictness —
/// P5-FX-005).
fn parse_host_port(input: &str) -> Result<(String, u16), String> {
    let (host, port) = input
        .rsplit_once(':')
        .ok_or_else(|| format!("endpoint `{input}` is not host:port"))?;
    let port = port
        .parse::<u16>()
        .map_err(|e| format!("port in `{input}`: {e}"))?;
    if host.is_empty() {
        return Err(format!("endpoint `{input}` has an empty host"));
    }
    if port == 0 {
        return Err(format!("port in `{input}` must be 1..=65535"));
    }
    Ok((host.to_string(), port))
}
