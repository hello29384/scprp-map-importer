//! `/upload` — accept an `.rbxl` map, store it, and return the ready-to-paste
//! SCP:RP loader addon (with the map's bearer token baked in) as a file
//! attachment, posted publicly in the channel.

use crate::progress::Progress;
use crate::storage::{AppState, MapMeta};
use rbx_map::terrain::Pieces;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::redirect::{Attempt, Policy};
use reqwest::{Client, Url};
use serenity::all::*;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;

const MAX_ATTACHMENT_REDIRECTS: usize = 5;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(180);

pub fn register() -> CreateCommand {
    CreateCommand::new("upload")
        .description("Upload a Roblox .rbxl map and get its SCP:RP loader addon")
        .add_option(
            CreateCommandOption::new(CommandOptionType::Attachment, "file", "The .rbxl map file")
                .required(true),
        )
        .add_option(signs_option())
        .add_option(no_signs_option())
        .add_option(small_terrain_option())
        .add_option(root_option())
}

/// The optional `signs` flag shared by the upload commands: opt in to baking
/// the sign text into the addon. Text is left out unless this is set.
pub fn signs_option() -> CreateCommandOption {
    CreateCommandOption::new(
        CommandOptionType::Boolean,
        "signs",
        "Include sign text in the script (off by default; signs load without text)",
    )
}

/// The legacy `no-signs` opt-out, still accepted. It always wins over
/// `signs`, so an old client's explicit refusal is never overridden.
pub fn no_signs_option() -> CreateCommandOption {
    CreateCommandOption::new(
        CommandOptionType::Boolean,
        "no-signs",
        "Leave sign text out of the script (legacy; overrides `signs`)",
    )
}

/// The optional `small-terrain` flag shared by the upload commands.
pub fn small_terrain_option() -> CreateCommandOption {
    CreateCommandOption::new(
        CommandOptionType::Boolean,
        "small-terrain",
        "Cut terrain into small mesh pieces (many more uploads; the default is wide pieces)",
    )
}

/// The optional `root` path shared by the upload commands.
pub fn root_option() -> CreateCommandOption {
    CreateCommandOption::new(
        CommandOptionType::String,
        "root",
        "Instance to import, e.g. Workspace/Map (default: auto-detect the map root)",
    )
}

/// The instance path to import, when the caller named one.
pub fn requested_root(cmd: &CommandInteraction) -> Option<String> {
    cmd.data.options().into_iter().find_map(|opt| match (opt.name, opt.value) {
        ("root", ResolvedValue::String(path)) => {
            let path = path.trim();
            (!path.is_empty()).then(|| path.to_string())
        }
        _ => None,
    })
}

/// How terrain is cut into pieces: small with `small-terrain` true, wide with
/// it false, else as configured.
pub fn terrain_pieces(cmd: &CommandInteraction) -> Option<Pieces> {
    cmd.data.options().into_iter().find_map(|opt| match (opt.name, opt.value) {
        ("small-terrain", ResolvedValue::Boolean(small)) => Some(if small { Pieces::Small } else { Pieces::Wide }),
        _ => None,
    })
}

/// Whether sign text goes in the script. Off by default; `signs:True` opts
/// in, while the legacy `no-signs:True` always wins when both are set.
pub fn wants_signs(cmd: &CommandInteraction) -> bool {
    signs_from_flags(cmd.data.options().into_iter().filter_map(|opt| match opt.value {
        ResolvedValue::Boolean(value) => Some((opt.name, value)),
        _ => None,
    }))
}

/// The option decision, factored out so it can be tested without a live
/// Discord interaction. Only explicit `true` values count; `false` is the
/// default for both flags, and the legacy removal flag wins.
fn signs_from_flags<'a>(flags: impl IntoIterator<Item = (&'a str, bool)>) -> bool {
    let mut signs = false;
    let mut remove = false;
    for (name, value) in flags {
        match (name, value) {
            ("signs", true) => signs = true,
            ("no-signs", true) => remove = true,
            _ => {}
        }
    }
    signs && !remove
}

fn too_big(limit: u64) -> String {
    format!("that file is over the {} MB limit", limit / (1024 * 1024))
}

/// Settings every attachment client shares. `referer(false)` matters because
/// reqwest otherwise copies the previous URL into the `Referer` header on a
/// followed redirect — the attachment's signed query would reach a new host.
fn attachment_defaults(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    builder
        .referer(false)
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(DOWNLOAD_TIMEOUT)
}

/// The client used for Discord attachment downloads. `https_only` rejects a
/// non-https hop before it is sent (including redirects), the custom resolver
/// keeps hostnames off private addresses, and the redirect policy checks every
/// hop. No hostname allowlist is used: Discord's CDN host graph isn't a stable
/// contract, and a hard-coded list would break attachment downloads.
fn attachment_client() -> Result<Client, String> {
    attachment_defaults(
        Client::builder()
            .https_only(true)
            .dns_resolver(Arc::new(PublicOnly))
            .redirect(Policy::custom(safe_attachment_redirect)),
    )
    .build()
    .map_err(|_| "download failed: could not start download".to_string())
}

/// Check one hop of an attachment fetch. A `Location` is resolved by reqwest
/// against the URL that produced it; we only inspect the result and never
/// carry the attachment's signed query onto a different target.
fn check_https_public(url: &Url) -> Result<(), &'static str> {
    if url.scheme() != "https" {
        return Err("attachment URL is not https");
    }
    match url.host() {
        Some(url::Host::Ipv4(ip)) if !is_public_v4(ip) => {
            Err("attachment URL points at a private address")
        }
        Some(url::Host::Ipv6(ip)) if !is_public_v6(ip) => {
            Err("attachment URL points at a private address")
        }
        Some(_) => Ok(()),
        None => Err("attachment URL has no host"),
    }
}

/// Follow at most [`MAX_ATTACHMENT_REDIRECTS`] hops, each an https URL at a
/// public address. `attempt.follow()` preserves reqwest's Location semantics;
/// inventing a URL by appending the original signed query would hand the
/// attachment signature to whatever host the redirect names.
fn safe_attachment_redirect(attempt: Attempt) -> reqwest::redirect::Action {
    if attempt.previous().len() >= MAX_ATTACHMENT_REDIRECTS {
        return attempt.error("too many redirects");
    }
    match check_https_public(attempt.url()) {
        Ok(()) => attempt.follow(),
        Err(reason) => attempt.error(reason),
    }
}

/// Reduce a transport error to a fixed category. reqwest's `Display` includes
/// the request URL (signature and all), so it is never used in a reply.
fn describe(e: &reqwest::Error) -> &'static str {
    if e.is_timeout() {
        "timed out"
    } else if e.is_connect() {
        "connection failed"
    } else if e.is_redirect() {
        "unsafe redirect"
    } else if e.is_builder() || e.is_request() {
        "request failed"
    } else if e.is_body() {
        "response body failed"
    } else {
        "request failed"
    }
}

/// Resolve names to public addresses only, so a hostname in a `Location`
/// cannot point the fetch at loopback or another private service.
struct PublicOnly;

impl Resolve for PublicOnly {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let found: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await?
                .filter(|addr| is_public_ip(addr.ip()))
                .collect();
            if found.is_empty() {
                return Err(format!("{host} does not resolve to a public address").into());
            }
            Ok(Box::new(found.into_iter()) as Addrs)
        })
    }
}

fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => is_public_v6(v6),
    }
}

fn is_public_v6(ip: std::net::Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_v4(v4);
    }
    let first = ip.segments()[0];
    // ::/8 is reserved by IETF; IANA hands out global unicast only from
    // 2000::/3. Everything else (ULA, link-local, multicast, ...) is out.
    if (first & 0xff00) == 0 {
        return false;
    }
    (first & 0xe000) == 0x2000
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

/// Fetch an attachment with the configured byte cap enforced on the bytes
/// actually received. `content_length()` and Discord's declared `size` are
/// only hints: a missing or lying header must not widen the budget, so the
/// running total is checked on every chunk. Transport errors are reduced to
/// fixed categories so a URL or query string never reaches a Discord reply.
async fn fetch_bounded(url: Url, limit: u64) -> Result<Vec<u8>, String> {
    fetch_bounded_with(attachment_client()?, url, limit).await
}

/// The body of [`fetch_bounded`], taking a client so tests can drive it with
/// local fake servers (which cannot offer the production https-only client).
async fn fetch_bounded_with(client: Client, url: Url, limit: u64) -> Result<Vec<u8>, String> {
    let mut response = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("download failed: {}", describe(&e)))?;
    if !response.status().is_success() {
        return Err(format!(
            "download failed: the server replied {}",
            response.status()
        ));
    }
    if response.content_length().is_some_and(|n| n > limit) {
        return Err(too_big(limit));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| format!("download failed: {}", describe(&e)))?
    {
        if bytes.len() as u64 + chunk.len() as u64 > limit {
            return Err(too_big(limit));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// Download a Discord attachment under `limit`. The declared size gives a
/// fast reject before any request; the fetch itself is still bounded above.
/// Discord supplies the URL, and attachment downloads need no credentials, so
/// nothing from the bot's environment is used for this egress. The URL's query
/// (including any signature) is never copied to a redirect target.
async fn download_attachment(url: &str, declared_size: u64, limit: u64) -> Result<Vec<u8>, String> {
    if declared_size > limit {
        return Err(too_big(limit));
    }
    let parsed = Url::parse(url)
        .map_err(|_| "download failed: invalid attachment URL".to_string())?;
    if parsed.scheme() != "https" {
        return Err("download failed: attachment URL is not https".to_string());
    }
    fetch_bounded(parsed, limit).await
}

pub async fn run(
    ctx: &Context,
    cmd: &CommandInteraction,
    state: &Arc<AppState>,
) -> Result<(), String> {
    // Parsing + conversion can take longer than Discord's 3s reply window.
    cmd.defer(&ctx.http)
        .await
        .map_err(|e| e.to_string())?;

    let attachment = cmd
        .data
        .options()
        .into_iter()
        .find_map(|opt| match opt.value {
            ResolvedValue::Attachment(a) => Some(a.clone()),
            _ => None,
        })
        .ok_or_else(|| "no file attached".to_string())?;

    let lower = attachment.filename.to_lowercase();
    let ok_ext = [".rbxl", ".rbxlx", ".rbxm", ".rbxmx"]
        .iter()
        .any(|e| lower.ends_with(e));
    if !ok_ext {
        return Err("please attach a .rbxl / .rbxlx / .rbxm / .rbxmx file".into());
    }

    let signs = wants_signs(cmd);
    let (owner, guild, _) = crate::commands::caller(cmd);
    let (progress, shown) = start_progress(ctx, cmd);
    let result = async {
        progress.stage("Downloading the file");
        let bytes = download_attachment(
            &attachment.url,
            attachment.size as u64,
            state.config.upload_max_bytes,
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
    finish(ctx, cmd, progress, shown, result, &attachment.filename, signs).await
}

/// Start showing an upload's progress in the command's message (see
/// [`crate::progress`]).
pub fn start_progress(ctx: &Context, cmd: &CommandInteraction) -> (Progress, JoinHandle<Option<Message>>) {
    let (progress, reports) = Progress::channel();
    let shown = tokio::spawn(crate::progress::show(ctx.http.clone(), cmd.clone(), reports));
    (progress, shown)
}

/// Stop showing progress, then put the upload's result (or error) in its
/// place.
pub async fn finish(
    ctx: &Context,
    cmd: &CommandInteraction,
    progress: Progress,
    shown: JoinHandle<Option<Message>>,
    result: Result<(MapMeta, String, Option<Vec<u8>>), String>,
    display: &str,
    signs: bool,
) -> Result<(), String> {
    drop(progress);
    let moved = shown.await.ok().flatten();
    match result {
        Ok((meta, script, preview)) => {
            send_result(ctx, cmd, display, &meta, script, signs, moved, preview).await
        }
        Err(e) => {
            if let Some(message) = moved {
                let _ = message.delete(&ctx.http).await;
            }
            Err(e)
        }
    }
}

/// Put the conversion summary and the generated addon in the command's
/// message (in place of its progress), or, once that can't be edited any
/// more, in a new message in the channel (removing `moved`, the progress
/// message there). Shared by every command that ingests a map.
#[allow(clippy::too_many_arguments)]
pub async fn send_result(
    ctx: &Context,
    cmd: &CommandInteraction,
    display: &str,
    meta: &MapMeta,
    script: String,
    signs: bool,
    moved: Option<Message>,
    preview: Option<Vec<u8>>,
) -> Result<(), String> {
    let no_signs = if signs || (meta.signs == 0 && meta.surface_guis == 0) {
        ""
    } else {
        "\n• Sign text: **left out** (pass `signs:True` to include it; signs load without text)"
    };
    let terrain = match meta.issue_counts.get("terrain_new_uploads") {
        Some(n) => format!(
            "\n• Terrain: **{n}** new asset(s) uploaded to Roblox. Roblox only shows a new mesh once its \
             moderation has passed, so terrain can be missing in game for a while; rejoin later to see it"
        ),
        None => String::new(),
    };
    let warnings: String = meta.warnings.iter().map(|w| format!("\n• ⚠️ {w}")).collect();
    let script = script.into_bytes();
    let script_kb = script.len() as f64 / 1024.0;
    let pages = meta.total.div_ceil(crate::storage::PAGE);
    let large = if script_kb > 250.0 {
        if signs {
            "\n• ⚠️ Large script; omit `signs` to leave the sign text out".to_string()
        } else {
            "\n• ⚠️ Large script; sign text is already left out".to_string()
        }
    } else {
        String::new()
    };
    let preview_note = if preview.is_some() { "\n• Preview: attached" } else { "" };
    let issues = if meta.issue_counts.is_empty() {
        String::new()
    } else {
        let parts: Vec<String> = meta
            .issue_counts
            .iter()
            .map(|(k, v)| format!("{k}: {v}"))
            .collect();
        format!("\n• Notes: {}", parts.join(", "))
    };
    let summary = format!(
        "**Map ready** — `{display}`\n\
         • Parts: **{}** exported ({} skipped)\n\
         • Pages: **{}**, script **{:.0} KB**\n\
         • Mesh assets: **{}**\n\
         • Lights: **{}**\n\
         • Groups: **{}**\n\
         • Surface GUIs: **{}**, signs: **{}**\n\
         • Map id: `{}`{no_signs}{terrain}{preview_note}{large}{warnings}{issues}",
        meta.exported_parts,
        meta.skipped_parts,
        pages,
        script_kb,
        meta.unique_mesh_ids,
        meta.lights,
        meta.groups,
        meta.surface_guis,
        meta.signs,
        meta.id
    );

    let file = CreateAttachment::bytes(
        script,
        format!("HttpMapLoader_{}.lua", meta.id),
    );
    let preview_file = preview.map(|png| CreateAttachment::bytes(png, format!("Map_{}.png", meta.id)));

    let edited = match moved {
        Some(_) => Err(serenity::Error::Other("the progress moved to the channel")),
        None => {
            let mut attachments = EditAttachments::new().add(file.clone());
            if let Some(preview) = &preview_file {
                attachments = attachments.add(preview.clone());
            }
            let edit = EditInteractionResponse::new()
                .content(summary.clone())
                .attachments(attachments);
            cmd.edit_response(&ctx.http, edit).await.map(|_| ())
        }
    };
    // Discord only lets a command's message be edited for 15 minutes; a map
    // that takes longer (terrain uploads) is posted in the channel instead.
    if let Err(e) = edited {
        if let Some(message) = moved {
            let _ = message.delete(&ctx.http).await;
        }
        let mut message = CreateMessage::new()
            .content(format!("<@{}> {summary}", cmd.user.id))
            .add_file(file);
        if let Some(preview) = preview_file {
            message = message.add_file(preview);
        }
        cmd.channel_id
            .send_message(&ctx.http, message)
            .await
            .map_err(|e2| format!("reply failed: {e}; posting in the channel failed too: {e2}"))?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Serve one raw HTTP response and return its URL. Raw bytes let the
    /// tests control Content-Length and chunking independently of axum.
    async fn serve_once(response: String) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            let _ = socket.read(&mut request).await;
            socket.write_all(response.as_bytes()).await.unwrap();
            let _ = socket.shutdown().await;
        });
        format!("http://{addr}/map.rbxl")
    }

    /// A client for the raw-HTTP fake servers. It keeps the redirect policy
    /// under test but drops https_only (the fakes cannot serve TLS), so the
    /// bounded-body checks still exercise the real download loop.
    fn fake_client() -> Client {
        Client::builder()
            .redirect(Policy::custom(safe_attachment_redirect))
            .build()
            .unwrap()
    }

    #[tokio::test]
    async fn declared_size_above_the_cap_is_rejected_before_any_request() {
        // A host that cannot be contacted: if the fast reject failed we would
        // see a connection error instead of the size error.
        let error = download_attachment("https://127.0.0.1:1/map.rbxl", 1000, 64)
            .await
            .unwrap_err();
        assert_eq!(error, too_big(64));
    }

    #[tokio::test]
    async fn non_https_attachment_urls_are_refused() {
        let error = download_attachment("http://example.com/map.rbxl", 1, 64)
            .await
            .unwrap_err();
        assert!(error.contains("not https"), "{error}");
    }

    #[tokio::test]
    async fn a_chunked_body_without_content_length_is_still_capped() {
        // No Content-Length at all, so the hint check cannot help. The only
        // protection is the running total across streamed chunks.
        let body = "x".repeat(4096);
        let response = format!(
            "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\ncontent-type: application/octet-stream\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n",
            body.len(),
            body
        );
        let url = serve_once(response).await;
        let parsed = Url::parse(&url).unwrap();
        let error = fetch_bounded_with(fake_client(), parsed, 64).await.unwrap_err();
        assert_eq!(error, too_big(64));
    }

    #[tokio::test]
    async fn a_small_body_is_downloaded_whole() {
        let response = "HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok".to_string();
        let url = serve_once(response).await;
        let parsed = Url::parse(&url).unwrap();
        assert_eq!(fetch_bounded_with(fake_client(), parsed, 64).await.unwrap(), b"ok");
    }

    #[tokio::test]
    async fn an_oversized_content_length_is_rejected_without_reading_the_body() {
        // Content-Length is only a hint, but a clearly oversized one may be
        // rejected up front; the streaming cap covers the lying-header case
        // tested above.
        let response = "HTTP/1.1 200 OK\r\ncontent-length: 1000\r\n\r\nok".to_string();
        let url = serve_once(response).await;
        let parsed = Url::parse(&url).unwrap();
        let error = fetch_bounded_with(fake_client(), parsed, 64).await.unwrap_err();
        assert_eq!(error, too_big(64));
    }

    #[test]
    fn the_cap_message_uses_the_configured_megabyte_limit() {
        assert_eq!(
            too_big(100 * 1024 * 1024),
            "that file is over the 100 MB limit"
        );
    }

    #[test]
    fn sign_text_is_opt_in_and_the_legacy_removal_flag_wins() {
        // No explicit flags is the common case: no text in the addon.
        assert!(!signs_from_flags([]));
        assert!(signs_from_flags([("signs", true)]));
        assert!(!signs_from_flags([("signs", false)]));
        // A false removal flag is just the default, not a removal request.
        assert!(signs_from_flags([("signs", true), ("no-signs", false)]));
        assert!(!signs_from_flags([("no-signs", true)]));
        // Both true, in either order: the old client's refusal wins.
        assert!(!signs_from_flags([("signs", true), ("no-signs", true)]));
        assert!(!signs_from_flags([("no-signs", true), ("signs", true)]));
    }

    /// A minimal Discord interaction carrying the given options. Built from
    /// the wire shape so the option wiring, not just the pure rule, is tested.
    fn interaction_with(options: serde_json::Value) -> CommandInteraction {
        serde_json::from_value(json!({
            "id": "1",
            "application_id": "2",
            "data": { "id": "3", "name": "upload", "type": 1, "options": options },
            "channel_id": "4",
            "token": "test-token",
            "version": 1,
            "locale": "en-US",
            "entitlements": [],
            "attachment_size_limit": 1
        }))
        .unwrap()
    }

    #[test]
    fn discord_options_drive_the_same_sign_decision() {
        let flag = |name: &str, value: bool| json!({ "name": name, "type": 5, "value": value });
        assert!(!wants_signs(&interaction_with(json!([]))));
        assert!(wants_signs(&interaction_with(json!([flag("signs", true)]))));
        assert!(!wants_signs(&interaction_with(json!([flag("no-signs", true)]))));
        assert!(!wants_signs(&interaction_with(json!([
            flag("signs", true),
            flag("no-signs", true)
        ]))));
        // An unrelated boolean option must not be read as a sign opt-in.
        assert!(!wants_signs(&interaction_with(json!([flag("small-terrain", true)]))));
    }

    #[test]
    fn both_sign_options_are_registered() {
        let command = register();
        // Serialised registration is what Discord receives; the order is
        // irrelevant, but both opt-in and legacy opt-out must be present.
        let json = serde_json::to_value(command).unwrap();
        let names: Vec<&str> = json["options"]
            .as_array()
            .unwrap()
            .iter()
            .map(|option| option["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"signs"), "{names:?}");
        assert!(names.contains(&"no-signs"), "{names:?}");
    }

    #[test]
    fn every_hop_must_be_https_at_a_public_address() {
        for url in [
            "http://cdn.example/map.rbxl",
            "https://127.0.0.1/map.rbxl",
            "https://10.1.2.3/map.rbxl",
            "https://169.254.169.254/latest/meta-data",
            "https://[::1]/map.rbxl",
            "https://[::ffff:192.168.0.1]/map.rbxl",
            "https://[4000::1]/map.rbxl", // outside 2000::/3
            "https://198.18.0.1/map.rbxl", // benchmarking range
            "ftp://cdn.example/map.rbxl",
        ] {
            assert!(check_https_public(&Url::parse(url).unwrap()).is_err(), "{url}");
        }
        assert!(check_https_public(&Url::parse("https://cdn.example/map.rbxl").unwrap()).is_ok());
        assert!(check_https_public(&Url::parse("https://8.8.8.8/map.rbxl").unwrap()).is_ok());
    }

    #[tokio::test]
    async fn the_production_downloader_refuses_http_without_any_explicit_check() {
        // `fetch_bounded` (not `download_attachment`) builds the real client,
        // so this verifies https_only rather than the caller's scheme guard.
        let url = serve_once("HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok".to_string()).await;
        let error = fetch_bounded(Url::parse(&url).unwrap(), 64).await.unwrap_err();
        assert!(error.contains("request failed"), "{error}");
        assert!(!error.contains("127.0.0.1"), "{error}");
    }

    /// A listener that counts requests, so a redirect the policy should have
    /// refused can be proven never to have been contacted.
    async fn serve_counting_sink() -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = std::sync::Arc::new(AtomicUsize::new(0));
        let seen = hits.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { break };
                seen.fetch_add(1, Ordering::SeqCst);
                let mut request = [0u8; 4096];
                let _ = socket.read(&mut request).await;
                let _ = socket
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                    .await;
            }
        });
        (format!("http://{addr}/private"), hits)
    }

    #[tokio::test]
    async fn a_downgrade_redirect_is_not_followed_and_the_signature_stays_private() {
        use std::sync::atomic::Ordering;
        let (target, hits) = serve_counting_sink().await;
        let origin = serve_once(format!(
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: {target}\r\nContent-Length: 0\r\n\r\n"
        ))
        .await;
        // The original URL carries a signed query. It must not be copied onto
        // the redirect target, nor echoed back in the error.
        let signed = format!("{origin}?signature=secret-signature-token");
        let error = fetch_bounded_with(fake_client(), Url::parse(&signed).unwrap(), 64)
            .await
            .unwrap_err();
        assert_eq!(hits.load(Ordering::SeqCst), 0, "the redirect target was contacted");
        assert!(error.contains("unsafe redirect"), "{error}");
        assert!(!error.contains("secret-signature-token"), "{error}");
        assert!(!error.contains("127.0.0.1"), "{error}");
    }

    /// A listener that records the raw request, so a followed redirect can be
    /// inspected for the header reqwest would otherwise add by default.
    async fn serve_recording_sink() -> (String, std::sync::Arc<std::sync::Mutex<String>>) {
        use std::sync::Mutex;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = std::sync::Arc::new(Mutex::new(String::new()));
        let seen = captured.clone();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 8192];
            let n = socket.read(&mut request).await.unwrap_or(0);
            *seen.lock().unwrap() = String::from_utf8_lossy(&request[..n]).into_owned();
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                .await;
        });
        (format!("http://{addr}/target"), captured)
    }

    #[tokio::test]
    async fn a_followed_redirect_never_sends_the_signed_url_as_referer() {
        let (target, seen) = serve_recording_sink().await;
        let origin = serve_once(format!(
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: {target}\r\nContent-Length: 0\r\n\r\n"
        ))
        .await;
        let signed = format!("{origin}?signature=secret-signature-token");
        // Production defaults (including referer(false)) with reqwest's
        // ordinary redirect following, so the local http hop is taken and the
        // header can be observed. The real policy would refuse this hop.
        let client = attachment_defaults(Client::builder()).build().unwrap();
        assert_eq!(
            fetch_bounded_with(client, Url::parse(&signed).unwrap(), 64)
                .await
                .unwrap(),
            b"ok"
        );
        let request = seen.lock().unwrap();
        assert!(
            !request.trim().is_empty(),
            "the redirect target was not contacted"
        );
        assert!(
            !request.to_ascii_lowercase().contains("referer:"),
            "a Referer header was sent: {request}"
        );
        assert!(
            !request.contains("secret-signature-token"),
            "the signed query leaked: {request}"
        );
    }

    #[tokio::test]
    async fn an_https_redirect_to_a_private_literal_is_refused_at_the_hop() {
        use std::sync::atomic::Ordering;
        let (target, hits) = serve_counting_sink().await;
        let private = target.replacen("http://", "https://", 1);
        let origin = serve_once(format!(
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: {private}\r\nContent-Length: 0\r\n\r\n"
        ))
        .await;
        let error = fetch_bounded_with(fake_client(), Url::parse(&origin).unwrap(), 64)
            .await
            .unwrap_err();
        assert_eq!(hits.load(Ordering::SeqCst), 0, "the private hop was contacted");
        assert!(error.contains("unsafe redirect"), "{error}");
    }
}
