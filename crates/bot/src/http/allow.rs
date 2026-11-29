//! Caller IP allowlist: by default only Roblox game servers may use the API.
//!
//! Behind cloudflared or a reverse proxy every connection arrives from the
//! proxy itself, so for connections from a trusted proxy (loopback by default)
//! the real caller is read from a header the proxy sets (`CF-Connecting-IP` by
//! default). Anyone else is judged by their socket address — the header is
//! ignored, so it can't be spoofed by connecting to `HTTP_BIND` directly.

use super::err;
use crate::storage::AppState;
use axum::{
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, StatusCode},
    middleware::Next,
    response::Response,
};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

/// Prefixes announced by Roblox's network (AS22697), aggregated. From RIPEstat
/// `announced-prefixes` for AS22697, 2026-09-24.
pub const ROBLOX_RANGES: &[&str] = &[
    "128.116.0.0/17",
    "103.140.28.0/23",
    "141.193.3.0/24",
    "205.201.62.0/24",
    "2620:135:6000::/40",
    "2620:2b:e000::/48",
];

/// An IP network, e.g. `128.116.0.0/17`. A bare address is a single host.
#[derive(Clone, Copy, Debug)]
pub struct Cidr {
    net: IpAddr,
    bits: u32,
}

impl Cidr {
    pub fn parse(s: &str) -> Result<Self, String> {
        let s = s.trim();
        let bad = || format!("bad IP range `{s}`");
        let (addr, bits) = match s.split_once('/') {
            Some((a, b)) => (a, Some(b)),
            None => (s, None),
        };
        let net = addr.parse::<IpAddr>().map_err(|_| bad())?.to_canonical();
        let width = width(net);
        let bits = match bits {
            Some(b) => b.parse().ok().filter(|&b| b <= width).ok_or_else(bad)?,
            None => width,
        };
        Ok(Cidr { net, bits })
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        if ip.is_ipv4() != self.net.is_ipv4() {
            return false;
        }
        self.bits == 0 || (bits_of(ip) ^ bits_of(self.net)) >> (width(ip) - self.bits) == 0
    }
}

fn width(ip: IpAddr) -> u32 {
    if ip.is_ipv4() {
        32
    } else {
        128
    }
}

fn bits_of(ip: IpAddr) -> u128 {
    match ip {
        IpAddr::V4(a) => u32::from(a).into(),
        IpAddr::V6(a) => a.into(),
    }
}

/// Parse `ALLOWED_IPS`-style lists: comma-separated ranges, where `roblox`
/// expands to [`ROBLOX_RANGES`].
pub fn parse_list(s: &str) -> Result<Vec<Cidr>, String> {
    let mut out = Vec::new();
    for item in s.split(',').map(str::trim).filter(|i| !i.is_empty()) {
        if item.eq_ignore_ascii_case("roblox") {
            for r in ROBLOX_RANGES {
                out.push(Cidr::parse(r)?);
            }
        } else {
            out.push(Cidr::parse(item)?);
        }
    }
    Ok(out)
}

/// Shared state trait so the same allowlist/rate middleware can guard both the
/// map-only router and the node router (which adds the admin endpoints).
pub trait HasAppState {
    fn app_state(&self) -> &AppState;
}

impl HasAppState for AppState {
    fn app_state(&self) -> &AppState {
        self
    }
}

impl HasAppState for crate::node::NodeState {
    fn app_state(&self) -> &AppState {
        &self.app
    }
}

/// Short, non-reversible tag for logging a rejected client without storing
/// the raw IP address.
fn hash_ip(ip: std::net::IpAddr) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    ip.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// Middleware: reject callers outside the allowlist with 403 before any
/// handler (or token check) runs.
pub async fn only_allowed<S>(
    State(state): State<Arc<S>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    req: Request,
    next: Next,
) -> Response
where
    S: HasAppState + Send + Sync + 'static,
{
    let app = state.app_state();
    let cfg = &app.config;
    let ip = client_ip(cfg, peer.ip(), req.headers());
    // A health check from the host itself doesn't come from Roblox, so it is
    // exempt from the allowlist — but never from the rate bucket below.
    let health_from_host = req.uri().path() == "/healthz" && peer.ip().is_loopback();
    if !health_from_host {
        if let Some(allowed) = &cfg.allowed_ips {
            match ip {
                Some(ip) if allowed.iter().any(|c| c.contains(ip)) => {}
                other => {
                    // Never log a raw client IP; keep only a short hash so
                    // repeated rejections can still be correlated.
                    let who = other.map_or_else(
                        || format!("{} (no client IP header)", hash_ip(peer.ip())),
                        hash_ip,
                    );
                    eprintln!("rejected HTTP request from {who}");
                    return err(StatusCode::FORBIDDEN, "Forbidden");
                }
            }
        }
    }
    let rate_ip = ip.unwrap_or(peer.ip());
    if !app.allow_request(rate_ip).await {
        // A trusted loopback proxy with no client-IP header still gets a
        // per-peer bucket; missing header must not mean unlimited requests.
        return super::too_many();
    }
    next.run(req).await
}

/// The real caller: the proxy-supplied header if the connection comes from a
/// trusted proxy, otherwise the socket peer. Used by the node activation
/// brute-force bucket too.
pub(crate) fn client_ip(
    cfg: &crate::config::Config,
    peer: IpAddr,
    headers: &HeaderMap,
) -> Option<IpAddr> {
    if !cfg.trusted_proxies.iter().any(|c| c.contains(peer)) {
        return Some(peer);
    }
    let value = headers.get(cfg.client_ip_header.as_str())?.to_str().ok()?;
    // X-Forwarded-For is a chain: the rightmost hop is the address the trusted
    // proxy actually saw. Any earlier hop is caller-supplied and untrusted.
    value.rsplit(',').next()?.trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn cidr_contains() {
        let roblox = parse_list("roblox").unwrap();
        let hit = |s| roblox.iter().any(|c| c.contains(ip(s)));
        assert!(hit("128.116.0.1"));
        assert!(hit("128.116.127.255"));
        assert!(!hit("128.116.128.0"));
        assert!(hit("::ffff:128.116.5.5"));
        assert!(hit("2620:135:6041::1"));
        assert!(!hit("2620:135:6100::1"));
        assert!(!hit("8.8.8.8"));
        assert!(Cidr::parse("0.0.0.0/0").unwrap().contains(ip("1.2.3.4")));
        assert!(Cidr::parse("::/0").unwrap().contains(ip("::1")));
        assert!(Cidr::parse("1.2.3.4").unwrap().contains(ip("1.2.3.4")));
        assert!(!Cidr::parse("1.2.3.4").unwrap().contains(ip("1.2.3.5")));
        assert!(Cidr::parse("1.2.3.4/33").is_err());
        assert!(Cidr::parse("nope").is_err());
    }

    /// Serve the real router on loopback and return the status line for a
    /// request for `path` carrying `header` (if any).
    fn config(rate_limit_per_min: u32, trusted: &str) -> crate::config::Config {
        crate::config::Config {
            discord_token: String::new(),
            public_base_url: String::new(),
            http_bind: String::new(),
            http_max_inflight: 8,
            data_dir: std::env::temp_dir(),
            asset_cache_dir: std::env::temp_dir(),
            allowed_ips: Some(parse_list("roblox").unwrap()),
            trusted_proxies: parse_list(trusted).unwrap(),
            client_ip_header: "cf-connecting-ip".into(),
            handler_role_id: 0,
            handler_roles: Default::default(),
            upload_max_bytes: 0,
            storage_max_bytes: 0,
            max_maps: 0,
            guild_storage_max_bytes: 0,
            guild_max_maps: 0,
            user_max_maps: 0,
            upload_queue: 0,
            rate_limit_per_min,
            roblox_api_key: None,
            upload_proxy_url: None,
            upload_proxy_token: None,
            roblox_creator_group_id: None,
            terrain_colliders: Default::default(),
            terrain_pieces: Default::default(),
            terrain_textures: Default::default(),
            mesh_collision: Default::default(),
            light_boost: 1.0,
        }
    }

    async fn status(path: &str, trusted: &str, header: Option<&str>) -> String {
        let config = config(0, trusted);
        let app = super::super::router(Arc::new(AppState::new(config, "")));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let service = app.into_make_service_with_connect_info::<SocketAddr>();
        tokio::spawn(async move { axum::serve(listener, service).await });
        let header = header.map_or(String::new(), |h| format!("CF-Connecting-IP: {h}\r\n"));
        let path = path.to_string();
        tokio::task::spawn_blocking(move || {
            use std::io::{Read, Write};
            let mut s = std::net::TcpStream::connect(addr).unwrap();
            write!(s, "GET {path} HTTP/1.1\r\nHost: x\r\n{header}Connection: close\r\n\r\n").unwrap();
            let mut out = String::new();
            s.read_to_string(&mut out).unwrap();
            out.lines().next().unwrap_or("").to_string()
        })
        .await
        .unwrap()
    }

    /// Send `count` requests to one router instance and return each response.
    async fn responses(
        path: &str,
        trusted: &str,
        header: Option<&str>,
        rate_limit_per_min: u32,
        count: usize,
        allowlist: bool,
    ) -> Vec<String> {
        let mut config = config(rate_limit_per_min, trusted);
        if !allowlist {
            config.allowed_ips = None;
        }
        let app = super::super::router(Arc::new(AppState::new(config, "")));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let service = app.into_make_service_with_connect_info::<SocketAddr>();
        tokio::spawn(async move { axum::serve(listener, service).await });
        let header = header.map_or(String::new(), |h| format!("CF-Connecting-IP: {h}\r\n"));
        let path = path.to_string();
        tokio::task::spawn_blocking(move || {
            (0..count)
                .map(|_| {
                    use std::io::{Read, Write};
                    let mut s = std::net::TcpStream::connect(addr).unwrap();
                    write!(s, "GET {path} HTTP/1.1\r\nHost: x\r\n{header}Connection: close\r\n\r\n").unwrap();
                    let mut out = String::new();
                    s.read_to_string(&mut out).unwrap();
                    out
                })
                .collect()
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn rate_limit_returns_429_and_retry_after() {
        let all = responses(
            "/v1/manifest",
            "127.0.0.1",
            Some("128.116.1.1"),
            1,
            2,
            true,
        )
        .await;
        // The first request passes the allowlist and rate limiter, then fails
        // auth (401). The second is refused by the bucket before auth.
        assert!(all[0].starts_with("HTTP/1.1 401"), "{}", all[0].lines().next().unwrap_or(""));
        assert!(all[1].starts_with("HTTP/1.1 429"), "{}", all[1].lines().next().unwrap_or(""));
        assert!(
            all[1].to_lowercase().contains("retry-after: 1"),
            "missing Retry-After: {}",
            all[1]
        );
    }

    #[tokio::test]
    async fn direct_loopback_without_a_proxy_header_is_rate_limited() {
        let all = responses("/v1/manifest", "127.0.0.1", None, 1, 2, false).await;
        assert!(all[0].starts_with("HTTP/1.1 401"), "{}", all[0]);
        assert!(all[1].starts_with("HTTP/1.1 429"), "{}", all[1]);
    }

    #[tokio::test]
    async fn healthz_is_rate_limited_even_though_it_bypasses_the_allowlist() {
        let all = responses("/healthz", "127.0.0.1", None, 1, 2, true).await;
        assert!(all[0].starts_with("HTTP/1.1 200"), "{}", all[0].lines().next().unwrap_or(""));
        assert!(all[1].starts_with("HTTP/1.1 429"), "{}", all[1].lines().next().unwrap_or(""));
    }

    #[test]
    fn forwarded_ip_uses_the_rightmost_hop_only_from_a_trusted_proxy() {
        let mut cfg = config(0, "127.0.0.1");
        cfg.client_ip_header = "x-forwarded-for".into();
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "8.8.8.8, 192.0.2.10, 128.116.1.9".parse().unwrap());
        assert_eq!(client_ip(&cfg, ip("127.0.0.1"), &headers), Some(ip("128.116.1.9")));
        // A direct caller (or an untrusted proxy) cannot spoof the header.
        assert_eq!(client_ip(&cfg, ip("10.0.0.1"), &headers), Some(ip("10.0.0.1")));
        let mut cfg = config(0, "10.0.0.0/8");
        cfg.client_ip_header = "x-forwarded-for".into();
        assert_eq!(client_ip(&cfg, ip("192.0.2.1"), &headers), Some(ip("192.0.2.1")));
    }

    #[tokio::test]
    async fn middleware_filters_callers() {
        // Via a trusted local proxy: the header decides.
        assert!(status("/v1/manifest", "127.0.0.1", Some("128.116.1.1")).await.contains("401"));
        assert!(status("/v1/manifest", "127.0.0.1", Some("8.8.8.8")).await.contains("403"));
        assert!(status("/v1/manifest", "127.0.0.1", None).await.contains("403"));
        // Not a trusted proxy: the header is ignored, so it can't be spoofed.
        assert!(status("/v1/manifest", "10.0.0.0/8", Some("128.116.1.1")).await.contains("403"));
        // Health checks from the host itself work even though it isn't Roblox.
        assert!(status("/healthz", "10.0.0.0/8", Some("8.8.8.8")).await.contains("200"));
    }
}
