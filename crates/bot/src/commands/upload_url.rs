//! `/upload-url` — like `/upload`, but the bot downloads the map from a link.
//! This gets around Discord's attachment size limit.
//!
//! In direct mode (no proxy configured), the bot makes the request from its
//! own network, so every address a link resolves to (including after redirects)
//! must be a public one. With `UPLOAD_PROXY_URL`, the private Worker performs
//! the fetch and checks its own redirect hops. Private, link-local and similar
//! ranges are refused so a link cannot reach sensitive local services.

use super::upload::{finish, no_signs_option, requested_root, root_option, signs_option, small_terrain_option, start_progress, terrain_pieces, wants_signs};
use crate::storage::AppState;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::redirect::{Attempt, Policy};
use reqwest::{Client, Url};
use serde_json::json;
use serenity::all::*;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

const MAX_REDIRECTS: usize = 5;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(180);

pub fn register() -> CreateCommand {
    CreateCommand::new("upload-url")
        .description("Download a Roblox map from a link and get its SCP:RP loader addon")
        .add_option(
            CreateCommandOption::new(
                CommandOptionType::String,
                "url",
                "Direct download link to a .rbxl/.rbxlx/.rbxm/.rbxmx (Google Drive and Dropbox share links work too)",
            )
            .required(true),
        )
        .add_option(signs_option())
        .add_option(no_signs_option())
        .add_option(small_terrain_option())
        .add_option(root_option())
}

pub async fn run(
    ctx: &Context,
    cmd: &CommandInteraction,
    state: &Arc<AppState>,
) -> Result<(), String> {
    // Downloading + converting takes well over Discord's 3s reply window.
    cmd.defer(&ctx.http)
        .await
        .map_err(|e| e.to_string())?;

    let raw = cmd
        .data
        .options()
        .into_iter()
        .find_map(|opt| match (opt.name, opt.value) {
            ("url", ResolvedValue::String(s)) => Some(s.trim().to_string()),
            _ => None,
        })
        .ok_or_else(|| "no url given".to_string())?;

    let url = direct_link(parse_url(&raw)?);
    let display = display_name(&url);
    let limit = state.config.upload_max_bytes;
    let signs = wants_signs(cmd);
    let (owner, guild, _) = crate::commands::caller(cmd);
    let (progress, shown) = start_progress(ctx, cmd);
    let result = async {
        progress.stage("Downloading the file");
        let bytes = fetch_checked(
            &url,
            limit,
            state.config.upload_proxy_url.as_deref(),
            state.config.upload_proxy_token.as_deref(),
        )
        .await?;
        let (meta, script) = state
            .add_map(
                bytes,
                signs,
                terrain_pieces(cmd),
                requested_root(cmd),
                guild,
                owner,
                &progress,
            )
            .await?;
        let preview = state.preview(&meta).await;
        Ok((meta, script, preview))
    }
    .await;
    finish(ctx, cmd, progress, shown, result, &display, signs).await
}

/// Parse and check a user-supplied URL: http(s) only, and a public IP if the
/// host is an address literal (hostnames are checked at DNS time instead).
pub(crate) fn parse_url(raw: &str) -> Result<Url, String> {
    let url = Url::parse(raw).map_err(|_| "that isn't a valid URL".to_string())?;
    check_url(&url)?;
    Ok(url)
}

fn check_url(url: &Url) -> Result<(), String> {
    if url.scheme() != "https" && url.scheme() != "http" {
        return Err("only http:// and https:// links are supported".into());
    }
    match url.host() {
        Some(url::Host::Ipv4(ip)) if !is_public(IpAddr::V4(ip)) => {
            Err("that link points at a private address".into())
        }
        Some(url::Host::Ipv6(ip)) if !is_public(IpAddr::V6(ip)) => {
            Err("that link points at a private address".into())
        }
        Some(_) => Ok(()),
        None => Err("that link has no host".into()),
    }
}

/// Rewrite common share-page links into their direct-download form.
pub(crate) fn direct_link(mut url: Url) -> Url {
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();

    // drive.google.com/file/d/<id>/view  ->  direct download of <id>.
    if host == "drive.google.com" {
        let segments: Vec<&str> = url.path_segments().map(|s| s.collect()).unwrap_or_default();
        let id = match segments.as_slice() {
            ["file", "d", id, ..] => Some(id.to_string()),
            _ => url
                .query_pairs()
                .find(|(k, _)| k == "id")
                .map(|(_, v)| v.into_owned()),
        };
        if let Some(id) = id {
            let mut direct = Url::parse("https://drive.usercontent.google.com/download")
                .expect("static url");
            direct
                .query_pairs_mut()
                .append_pair("id", &id)
                .append_pair("export", "download")
                .append_pair("confirm", "t");
            return direct;
        }
    }

    // Dropbox share links serve a preview page unless dl=1.
    if host == "dropbox.com" || host.ends_with(".dropbox.com") {
        let pairs: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(k, _)| k != "dl")
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        url.query_pairs_mut()
            .clear()
            .extend_pairs(pairs)
            .append_pair("dl", "1");
    }

    url
}

/// A short label for the reply: the link's file name, else its host.
fn display_name(url: &Url) -> String {
    url.path_segments()
        .and_then(|mut s| s.next_back())
        .filter(|name| !name.is_empty() && name.contains('.'))
        .map(str::to_string)
        .unwrap_or_else(|| url.host_str().unwrap_or("link").to_string())
}

/// Download `url`, refusing anything over `limit` bytes. When a private fetch
/// proxy is configured, the target hostname is resolved and contacted only by
/// that proxy; failures never fall back to a direct request from the bot.
/// A downloaded body plus the content type the server claimed, so a wrong
/// payload can be reported precisely instead of guessed at.
#[derive(Debug)]
struct Downloaded {
    bytes: Vec<u8>,
    content_type: Option<String>,
}

async fn download(
    url: &Url,
    limit: u64,
    proxy_url: Option<&str>,
    proxy_token: Option<&str>,
) -> Result<Downloaded, String> {
    match (proxy_url, proxy_token) {
        (Some(proxy_url), Some(proxy_token)) => {
            download_via_proxy(url, limit, proxy_url, proxy_token).await
        }
        (None, None) => download_direct(url, limit).await,
        _ => Err("upload proxy URL and token must be configured together".into()),
    }
}

async fn download_direct(url: &Url, limit: u64) -> Result<Downloaded, String> {
    let client = Client::builder()
        .dns_resolver(Arc::new(PublicOnly))
        .redirect(Policy::custom(follow_redirect))
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(DOWNLOAD_TIMEOUT)
        .build()
        .map_err(|_| "could not start download".to_string())?;
    let response = client
        .get(url.clone())
        .send()
        .await
        .map_err(|e| format!("download failed: {}", describe(&e)))?;
    read_limited(response, limit).await
}

async fn download_via_proxy(
    url: &Url,
    limit: u64,
    proxy_url: &str,
    proxy_token: &str,
) -> Result<Downloaded, String> {
    let endpoint = Url::parse(proxy_url).map_err(|_| "upload proxy URL is invalid".to_string())?;
    let client = Client::builder()
        .redirect(Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(DOWNLOAD_TIMEOUT)
        .build()
        .map_err(|_| "could not start proxied download".to_string())?;
    let response = client
        .post(endpoint)
        .bearer_auth(proxy_token)
        .header("content-type", "application/json")
        .body(json!({ "url": url.as_str() }).to_string())
        .send()
        .await
        .map_err(|e| format!("proxied download failed: {}", describe(&e)))?;
    read_limited(response, limit).await
}

async fn read_limited(mut response: reqwest::Response, limit: u64) -> Result<Downloaded, String> {
    let status = response.status();
    if !status.is_success() {
        return Err(format!("download failed: the server replied {status}"));
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let too_big = || format!("that file is over the {} MB limit", limit / (1024 * 1024));
    if response.content_length().is_some_and(|n| n > limit) {
        return Err(too_big());
    }

    // Content-Length can be missing or wrong, so enforce the cap while reading.
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| format!("download failed: {}", describe(&e)))?
    {
        if bytes.len() as u64 + chunk.len() as u64 > limit {
            return Err(too_big());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(Downloaded { bytes, content_type })
}

/// Download an already-checked URL and reject anything that isn't a Roblox
/// place file. Shared by `/upload-url` and `local-convert --url` so both use
/// the same proxy policy, redirect checks and size cap. Errors are already
/// sanitised: they never contain the request URL, its query/fragment or the
/// proxy token.
pub(crate) async fn fetch_checked(
    url: &Url,
    limit: u64,
    proxy_url: Option<&str>,
    proxy_token: Option<&str>,
) -> Result<Vec<u8>, String> {
    let downloaded = download(url, limit, proxy_url, proxy_token).await?;
    if !looks_like_roblox_file(&downloaded.bytes) {
        return Err(format!(
            "that link returned {}, not a Roblox map file. Use a direct download link.",
            describe_payload(downloaded.content_type.as_deref(), downloaded.bytes.len())
        ));
    }
    Ok(downloaded.bytes)
}

/// Follow at most [`MAX_REDIRECTS`] redirects, each to an allowed URL.
fn follow_redirect(attempt: Attempt) -> reqwest::redirect::Action {
    if attempt.previous().len() >= MAX_REDIRECTS {
        return attempt.error("too many redirects");
    }
    match check_url(attempt.url()) {
        Ok(()) => attempt.follow(),
        Err(e) => attempt.error(e),
    }
}

/// A safe error category that never includes request URLs, proxy credentials,
/// signed query strings or transport internals in Discord replies/logs.
fn describe(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "timed out"
    } else if e.is_connect() {
        "connection failed"
    } else if e.is_request() {
        "request failed"
    } else if e.is_body() {
        "response body failed"
    } else {
        "request failed"
    }
    .into()
}

/// Binary files start with `<roblox!`, XML ones with `<roblox ` (after any BOM
/// or whitespace). Catches share links that returned an HTML page instead.
fn looks_like_roblox_file(bytes: &[u8]) -> bool {
    let body = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    let start = body
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(body.len());
    body[start..].starts_with(b"<roblox")
}

/// Describe a wrong payload as `content-type (size)` for an error message.
fn describe_payload(content_type: Option<&str>, len: usize) -> String {
    format!("{} ({})", content_kind(content_type), human_size(len))
}

/// Reduce a server-supplied content type to a short plain-ASCII token, so an
/// untrusted response can never inject markup, mentions or newlines into a
/// Discord message.
fn content_kind(content_type: Option<&str>) -> String {
    let raw = content_type
        .unwrap_or("")
        .split_whitespace()
        .next()
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '+' | '-' | '.'))
        .take(40)
        .collect();
    if cleaned.is_empty() {
        "an unknown content type".to_string()
    } else {
        cleaned
    }
}

fn human_size(len: usize) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    let n = len as f64;
    if n >= MB {
        format!("{:.1} MB", n / MB)
    } else if n >= KB {
        format!("{:.1} KB", n / KB)
    } else {
        format!("{len} B")
    }
}

/// DNS resolver that only returns public addresses, so a hostname can't be
/// pointed at the bot's own network.
pub(crate) struct PublicOnly;

impl Resolve for PublicOnly {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let found: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await?
                .filter(|addr| is_public(addr.ip()))
                .collect();
            if found.is_empty() {
                return Err(format!("{host} does not resolve to a public address").into());
            }
            Ok(Box::new(found.into_iter()) as Addrs)
        })
    }
}

/// Whether an address is reachable on the public internet (a stable stand-in
/// for the unstable `IpAddr::is_global`).
pub(crate) fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => {
            // Mapped addresses are IPv4 nodes; their policy stays the v4 one.
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_v4(v4);
            }
            // The well-known NAT64 prefix (RFC 6052) also embeds an IPv4
            // address, in the low 32 bits. It lies inside ::/8 but is a real
            // globally reachable pathway, so judge the embedded v4 address
            // rather than rejecting the prefix wholesale.
            if let Some(v4) = nat64_embedded_v4(&v6) {
                return is_public_v4(v4);
            }
            let first = v6.segments()[0];
            // The rest of ::/8 is reserved by IETF (IANA IPv6 Address Space
            // registry; RFC 4291 section 4), including ::/96 compatible and
            // ::1:0:0:0. The mask covers the whole /8; `first == 0` alone
            // would cover only the /16.
            if (first & 0xff00) == 0 {
                return false;
            }
            // IANA assigns global unicast only from 2000::/3; the rest of
            // the space (fc00::/7 ULA, fe80::/10 link-local, fec0::/10
            // site-local, ff00::/8 multicast, ...) is reserved. `0xe000`
            // masks the top three bits, i.e. the whole /3.
            (first & 0xe000) == 0x2000
        }
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || a == 0 // "this network"
        || a >= 240 // reserved
        || (a == 100 && (64..128).contains(&b)) // carrier-grade NAT
        || (a == 198 && (18..20).contains(&b))) // benchmarking 198.18.0.0/15
}

/// The RFC 6052 well-known NAT64 prefix `64:ff9b::/96`. Its IPv4 address
/// occupies the low 32 bits; operator-specific prefixes are not well known
/// and cannot be recognised here (documented as a residual gap in tests).
fn nat64_embedded_v4(ip: &Ipv6Addr) -> Option<Ipv4Addr> {
    let segments = ip.segments();
    (segments[0] == 0x0064
        && segments[1] == 0xff9b
        && segments[2..6].iter().all(|&part| part == 0))
    .then(|| {
        Ipv4Addr::new(
            (segments[6] >> 8) as u8,
            segments[6] as u8,
            (segments[7] >> 8) as u8,
            segments[7] as u8,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_exposes_both_sign_flags() {
        // `/upload-url` must offer the same opt-in as `/upload` while keeping
        // the legacy opt-out; `wants_signs` already decides between them.
        let command = serde_json::to_value(register()).unwrap();
        let names: Vec<&str> = command["options"]
            .as_array()
            .unwrap()
            .iter()
            .map(|option| option["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"url"), "{names:?}");
        assert!(names.contains(&"signs"), "{names:?}");
        assert!(names.contains(&"no-signs"), "{names:?}");
        assert!(names.contains(&"small-terrain"), "{names:?}");
        assert!(names.contains(&"root"), "{names:?}");
    }

    #[test]
    fn rejects_private_and_odd_urls() {
        for bad in [
            "ftp://example.com/map.rbxl",
            "http://127.0.0.1/map.rbxl",
            "http://10.1.2.3/map.rbxl",
            "http://169.254.169.254/latest/meta-data",
            "http://[::1]/map.rbxl",
            "http://[::ffff:192.168.0.1]/map.rbxl",
            "file:///etc/passwd",
        ] {
            assert!(parse_url(bad).is_err(), "{bad} should be refused");
        }
        assert!(parse_url("https://example.com/map.rbxl").is_ok());
        assert!(parse_url("https://8.8.8.8/map.rbxl").is_ok());
    }

    #[test]
    fn public_ip_filter_boundaries() {
        // IPv4-mapped addresses keep the v4 policy, so a mapped global stays
        // public even though ::ffff:/96 lies inside the reserved ::/8.
        for private in [
            "::127.0.0.1",      // deprecated IPv4-compatible ::/96
            "::10.0.0.1",
            "::192.168.1.1",
            "::ffff:127.0.0.1", // mapped loopback
            "::1:0:0:0",        // != ::/96, but still inside reserved ::/8
            "0001::1",          // inside ::/8, outside the /16
            "00ff::1",          // last /16 of ::/8
            "0100::1",          // 0100::/8, reserved by IETF
            "1fff::1",          // just below 2000::/3
            "4000::1",          // just above 2000::/3
        ] {
            assert!(!is_public(private.parse().unwrap()), "{private}");
        }
        for public in [
            "::ffff:8.8.8.8",   // mapped global
            "2000::1",          // first address of 2000::/3
            "3fff:ffff:ffff:ffff:ffff:ffff:ffff:ffff", // last of 2000::/3
            "2001:4860:4860::8888",
            "2606:4700:4700::1111",
        ] {
            assert!(is_public(public.parse().unwrap()), "{public}");
        }

        // RFC 6052 well-known NAT64 (64:ff9b::/96): the embedded IPv4 is
        // judged by the v4 rules, so a translated private address cannot
        // bypass the filter. RFC 8215 local-use 64:ff9b:1::/48 is not
        // globally reachable and stays refused.
        for private in [
            "64:ff9b::127.0.0.1",
            "64:ff9b::10.0.0.1",
            "64:ff9b::192.168.1.1",
            "64:ff9b::0.0.0.0",
            "64:ff9b:1::1",
            "64:ff9a::8.8.8.8", // one nibble off the well-known prefix
        ] {
            assert!(!is_public(private.parse().unwrap()), "{private}");
        }
        for public in ["64:ff9b::8.8.8.8", "64:ff9b::1.1.1.1"] {
            assert!(is_public(public.parse().unwrap()), "{public}");
        }
        // Residual: an operator's network-specific NAT64 prefix inside
        // 2000::/3 is indistinguishable from ordinary global unicast here,
        // so its embedded IPv4 is not inspected.

        // Deprecated site-local fec0::/10, alongside the already-refused
        // link-local and multicast neighbours.
        for private in [
            "fec0::1",
            "feff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
            "fe80::1",
            "ff02::1",
        ] {
            assert!(!is_public(private.parse().unwrap()), "{private}");
        }

        // Benchmarking 198.18.0.0/15, with both neighbouring /16s kept.
        for private in ["198.18.0.0", "198.18.0.1", "198.19.255.255"] {
            assert!(!is_public(private.parse().unwrap()), "{private}");
        }
        for public in ["198.17.255.255", "198.20.0.0", "8.8.8.8", "1.1.1.1"] {
            assert!(is_public(public.parse().unwrap()), "{public}");
        }
    }

    #[test]
    fn parse_url_refuses_the_reserved_literals() {
        for bad in [
            "http://[::127.0.0.1]/map.rbxl",
            "http://[::1:0:0:0]/map.rbxl",
            "http://[00ff::1]/map.rbxl",
            "http://[0100::1]/map.rbxl",
            "http://[64:ff9b::127.0.0.1]/map.rbxl",
            "http://[fec0::1]/map.rbxl",
            "http://198.18.0.1/map.rbxl",
            "http://198.19.255.255/map.rbxl",
        ] {
            assert!(parse_url(bad).is_err(), "{bad} should be refused");
        }
        for ok in [
            "http://[2000::1]/map.rbxl",
            "http://[64:ff9b::8.8.8.8]/map.rbxl",
            "http://[2606:4700:4700::1111]/map.rbxl",
            "http://198.17.255.255/map.rbxl",
            "http://198.20.0.0/map.rbxl",
        ] {
            assert!(parse_url(ok).is_ok(), "{ok} should be accepted");
        }
    }

    #[test]
    fn rewrites_share_links() {
        let drive = direct_link(parse_url("https://drive.google.com/file/d/AbC123/view?usp=sharing").unwrap());
        assert_eq!(
            drive.as_str(),
            "https://drive.usercontent.google.com/download?id=AbC123&export=download&confirm=t"
        );
        let dropbox = direct_link(parse_url("https://www.dropbox.com/scl/fi/x/map.rbxl?rlkey=k&dl=0").unwrap());
        assert_eq!(dropbox.as_str(), "https://www.dropbox.com/scl/fi/x/map.rbxl?rlkey=k&dl=1");
        let plain = direct_link(parse_url("https://example.com/map.rbxl").unwrap());
        assert_eq!(plain.as_str(), "https://example.com/map.rbxl");
    }

    #[test]
    fn names_and_sniffing() {
        assert_eq!(display_name(&parse_url("https://x.com/a/map.rbxl").unwrap()), "map.rbxl");
        assert_eq!(display_name(&parse_url("https://x.com/download?id=1").unwrap()), "x.com");
        assert!(looks_like_roblox_file(b"<roblox!\x89\xff"));
        assert!(looks_like_roblox_file(b"\xEF\xBB\xBF\n<roblox version=\"4\">"));
        assert!(!looks_like_roblox_file(b"<!DOCTYPE html><html>"));
    }

    #[test]
    fn content_kind_sanitizes_and_falls_back() {
        assert_eq!(content_kind(Some("text/html; charset=utf-8")), "text/html");
        assert_eq!(content_kind(Some("XSS/INJECT <script>")), "xss/inject");
        assert_eq!(content_kind(Some("   ")), "an unknown content type");
        assert_eq!(content_kind(None), "an unknown content type");
        assert_eq!(content_kind(Some("application/octet-stream")), "application/octet-stream");
    }

    #[test]
    fn human_size_formats() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1024), "1.0 KB");
        assert_eq!(human_size(1536), "1.5 KB");
        assert_eq!(human_size(1024 * 1024), "1.0 MB");
        assert_eq!(human_size(2 * 1024 * 1024 + 1024 * 512), "2.5 MB");
    }

    #[test]
    fn describe_payload_combines_kind_and_size() {
        assert_eq!(describe_payload(Some("text/html"), 14592), "text/html (14.2 KB)");
        assert_eq!(describe_payload(None, 0), "an unknown content type (0 B)");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn configured_proxy_receives_the_target_and_auth_without_direct_fallback() {
        use axum::http::HeaderMap;
        use axum::response::IntoResponse;
        use axum::routing::post;
        use std::sync::Mutex;

        let seen: Arc<Mutex<Option<(String, String)>>> = Arc::new(Mutex::new(None));
        let captured = seen.clone();
        let app = axum::Router::new().route(
            "/fetch",
            post(move |headers: HeaderMap, body: String| {
                let captured = captured.clone();
                async move {
                    let request: serde_json::Value = serde_json::from_str(&body).unwrap();
                    *captured.lock().unwrap() = Some((
                        request["url"].as_str().unwrap().to_string(),
                        headers
                            .get("authorization")
                            .unwrap()
                            .to_str()
                            .unwrap()
                            .to_string(),
                    ));
                    (
                        [("content-type", "application/octet-stream")],
                        b"<roblox version=\"4\"></roblox>".to_vec(),
                    )
                        .into_response()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = format!("http://{}/fetch", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let target = parse_url("https://never-contacted.invalid/map.rbxl?signature=private").unwrap();
        let token = "proxy-token-that-must-not-leak";
        let downloaded = download(&target, 1024, Some(&proxy), Some(token))
            .await
            .unwrap();
        assert_eq!(downloaded.bytes, b"<roblox version=\"4\"></roblox>");
        assert_eq!(
            downloaded.content_type.as_deref(),
            Some("application/octet-stream")
        );
        let (url, authorization) = seen.lock().unwrap().clone().unwrap();
        assert_eq!(url, target.as_str());
        assert_eq!(authorization, format!("Bearer {token}"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn proxy_errors_are_safe_and_never_fall_back() {
        use axum::routing::post;
        let app = axum::Router::new().route(
            "/fetch",
            post(|| async { (axum::http::StatusCode::BAD_GATEWAY, "private upstream detail") }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = format!("http://{}/fetch", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let target = parse_url("https://never-contacted.invalid/map.rbxl?signature=private").unwrap();
        let error = download(&target, 1024, Some(&proxy), Some("proxy-secret"))
            .await
            .unwrap_err();
        assert!(error.contains("502"), "{error}");
        assert!(!error.contains("private"), "{error}");
        assert!(!error.contains("proxy-secret"), "{error}");
        assert!(!error.contains("signature=private"), "{error}");
    }

    // Loopback-only redirect harness. Fake keys and local listeners throughout:
    // nothing here reaches a real host or uses a real credential.

    use std::sync::atomic::AtomicUsize;

    /// Resolve any name to a local listener's port, so redirect chains through
    /// hostnames can be exercised without DNS or network egress.
    struct LoopbackDns(u16);

    impl Resolve for LoopbackDns {
        fn resolve(&self, _name: Name) -> Resolving {
            let port = self.0;
            Box::pin(async move {
                Ok(Box::new(std::iter::once(SocketAddr::from(([127, 0, 0, 1], port)))) as Addrs)
            })
        }
    }

    #[derive(Default)]
    struct SinkHits {
        requests: AtomicUsize,
        auth: AtomicUsize,
    }

    /// reqwest's redirect error only prints "error following redirect for url"
    /// at the top level; the policy's own message is in the error chain.
    fn error_chain(error: &(dyn std::error::Error + 'static)) -> String {
        let mut text = error.to_string();
        let mut cause = error.source();
        while let Some(next) = cause {
            text.push(' ');
            text.push_str(&next.to_string());
            cause = next.source();
        }
        text
    }

    async fn record_hit(
        axum::extract::State(sink): axum::extract::State<Arc<SinkHits>>,
        headers: axum::http::HeaderMap,
    ) -> axum::http::StatusCode {
        use std::sync::atomic::Ordering;
        sink.requests.fetch_add(1, Ordering::SeqCst);
        if headers.contains_key("authorization") {
            sink.auth.fetch_add(1, Ordering::SeqCst);
        }
        axum::http::StatusCode::OK
    }

    async fn redirect_to(
        axum::extract::State(location): axum::extract::State<String>,
    ) -> axum::response::Response {
        use axum::response::IntoResponse;
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("location", location.parse().unwrap());
        (axum::http::StatusCode::TEMPORARY_REDIRECT, headers).into_response()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn proxy_post_does_not_follow_a_redirect_with_the_bearer_token() {
        use std::sync::atomic::Ordering;

        let sink_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let sink_url = format!("http://{}/record", sink_listener.local_addr().unwrap());
        let sink = Arc::new(SinkHits::default());
        let sink_app = axum::Router::new()
            .route(
                "/record",
                axum::routing::post(record_hit).get(record_hit),
            )
            .with_state(sink.clone());
        tokio::spawn(async move { axum::serve(sink_listener, sink_app).await.unwrap() });

        let origin_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}/fetch", origin_listener.local_addr().unwrap());
        let origin_app = axum::Router::new()
            .route("/fetch", axum::routing::post(redirect_to))
            .with_state(sink_url);
        tokio::spawn(async move { axum::serve(origin_listener, origin_app).await.unwrap() });

        let target = parse_url("https://never-contacted.invalid/map.rbxl").unwrap();
        let fake_key = "loopback-proxy-fake-key";
        let error = download_via_proxy(&target, 1024, &origin, fake_key)
            .await
            .unwrap_err();
        assert!(error.contains("307"), "{error}");
        assert_eq!(sink.requests.load(Ordering::SeqCst), 0, "a 3xx must not be followed");
        assert_eq!(sink.auth.load(Ordering::SeqCst), 0, "the bearer token must not travel");
        assert!(!error.contains(fake_key), "{error}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_redirect_to_a_private_address_is_refused_at_the_hop() {
        use std::sync::atomic::Ordering;

        let sink_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        // An IP literal, so `check_url` sees the private address directly.
        let private = format!("http://{}/private", sink_listener.local_addr().unwrap());
        let sink = Arc::new(SinkHits::default());
        let sink_app = axum::Router::new()
            .route("/private", axum::routing::get(record_hit))
            .with_state(sink.clone());
        tokio::spawn(async move { axum::serve(sink_listener, sink_app).await.unwrap() });

        let origin_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}/start", origin_listener.local_addr().unwrap());
        let origin_app = axum::Router::new()
            .route("/start", axum::routing::get(redirect_to))
            .with_state(private);
        tokio::spawn(async move { axum::serve(origin_listener, origin_app).await.unwrap() });

        // The same custom policy `download_direct` installs. The first hop is
        // a loopback listener; the target must be rejected before it is hit.
        let client = Client::builder()
            .redirect(Policy::custom(follow_redirect))
            .build()
            .unwrap();
        let error = client.get(origin).send().await.unwrap_err();
        assert!(error_chain(&error).contains("private address"), "{error:?}");
        assert_eq!(sink.requests.load(Ordering::SeqCst), 0, "a private hop must not be contacted");
    }

    #[derive(Clone)]
    struct Chain {
        next: String,
        hits: Arc<AtomicUsize>,
    }

    async fn hop(
        axum::extract::State(chain): axum::extract::State<Chain>,
        axum::extract::Path(n): axum::extract::Path<u32>,
    ) -> axum::response::Response {
        use axum::response::IntoResponse;
        use std::sync::atomic::Ordering;
        chain.hits.fetch_add(1, Ordering::SeqCst);
        // Bound a regression to an unbounded redirect loop; the test's hit
        // count still distinguishes our cap from reqwest's default one.
        if n > MAX_REDIRECTS as u32 + 2 {
            return axum::http::StatusCode::OK.into_response();
        }
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "location",
            format!("{}/hop/{}", chain.next, n + 1).parse().unwrap(),
        );
        (axum::http::StatusCode::TEMPORARY_REDIRECT, headers).into_response()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn redirect_chain_stops_at_the_per_hop_limit() {
        use std::sync::atomic::Ordering;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://hop.test:{port}");
        let hits = Arc::new(AtomicUsize::new(0));
        let app = axum::Router::new()
            .route("/hop/:n", axum::routing::get(hop))
            .with_state(Chain { next: base.clone(), hits: hits.clone() });
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let client = Client::builder()
            .dns_resolver(Arc::new(LoopbackDns(port)))
            .redirect(Policy::custom(follow_redirect))
            .build()
            .unwrap();
        let error = client.get(format!("{base}/hop/0")).send().await.unwrap_err();
        assert!(error_chain(&error).contains("too many redirects"), "{error:?}");
        // `previous()` includes the original URL, so the `>=` check in
        // `follow_redirect` stops after MAX_REDIRECTS requests, not one more.
        assert_eq!(
            hits.load(Ordering::SeqCst),
            MAX_REDIRECTS,
            "the chain must stop at our cap, not reqwest's default of 10"
        );
    }
}
