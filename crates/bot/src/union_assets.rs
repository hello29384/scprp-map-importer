//! Rebuilding unions from their parts (see `rbx_map::unions`).
//!
//! Each union's CSG asset is downloaded through Open Cloud's Asset Delivery
//! API (`ROBLOX_API_KEY` needs the Legacy Asset permission), a few at a time,
//! and cached in `ASSET_CACHE_DIR/unions/<id>.rbxm` (by default
//! `DATA_DIR/unions`) so each asset is fetched once across all maps. Nested
//! unions are fetched in further rounds. A union whose asset can't be fetched
//! or read stays a box.

use crate::config::Config;
use crate::progress::Progress;
use rbx_map::unions::{expand_union_with_issues, is_embedded_asset_id, parse_union_asset, UnionAsset, UnionIssues};
use rbx_map::MapData;
use reqwest::{Client, StatusCode};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub(crate) const DELIVERY: &str = "https://apis.roblox.com/asset-delivery-api/v1/assetId";
/// Downloads in flight at once.
const PARALLEL: usize = 8;
const ATTEMPTS: u32 = 5;

/// What happened to a map's unions.
#[derive(Default, Debug)]
pub struct Report {
    /// Unions replaced by their parts.
    pub rebuilt: usize,
    /// Distinct assets that couldn't be downloaded or read.
    pub failed_assets: usize,
    /// Distinct assets of old-style unions, whose parts can't be downloaded
    /// at all (see `rbx_map::unions::LEGACY_UNION`). Not counted as failed.
    pub legacy_assets: usize,
    /// Distinct assets whose finished shape is in a format that can't be
    /// read (see `rbx_map::csg::parse`), and the first reason.
    pub unreadable_shapes: usize,
    pub shape_problem: Option<String>,
    /// Assets whose on-disk cache entry existed but failed full validation.
    /// The entry is preserved (never deleted or overwritten), so the same
    /// asset is refetched again on the next run; this makes that repeated
    /// work explicit rather than looking like a one-off fetch failure.
    pub cache_refetched: usize,
    /// First asset id whose cache entry had to be refetched.
    pub cache_refetch_id: Option<String>,
    /// No API key configured, so nothing was attempted.
    pub off: bool,
    /// The first download error, for the log.
    pub error: Option<String>,
}

/// Replace every union box in `map` that can be rebuilt with the union's
/// parts, updating the part count and upload notes.
pub async fn rebuild(config: &Config, mut map: MapData, progress: &Progress) -> Result<(MapData, Report), String> {
    let mut report = Report::default();
    if map.unions.is_empty() {
        map.embedded_unions.clear();
        return Ok((map, report));
    }
    if config.roblox_api_key.is_none() {
        report.off = true;
    }
    // Unions whose parts are in the file are local assets. Hold them for the
    // same expansion pass as downloaded ones, so nested asset ids discovered
    // in them are fetched before their shape is worked out.
    let embedded = std::mem::take(&mut map.embedded_unions);
    let assets = fetch_all(config, config.roblox_api_key.as_deref(), &map, &embedded, &mut report, progress).await;
    progress.stage("Rebuilding unions");

    // Expanding and carving is CPU work: off the async threads, on every core.
    let (map, rebuilt, csg_issues) = tokio::task::spawn_blocking(move || {
        use rayon::prelude::*;
        let unions: HashMap<usize, &rbx_map::unions::UnionRef> = map.unions.iter().map(|u| (u.row, u)).collect();
        // A union that can't be rebuilt stays a box, with the boxes standing
        // in for its collision shape if it has them.
        // Rebuilt: its parts. Not: its rows, and whether it got stand-ins.
        // Each item carries its own issue counters; rayon cannot merge into a
        // shared accumulator, so they are merged on the main thread below.
        type Expanded = (Result<Vec<serde_json::Value>, (Vec<serde_json::Value>, bool)>, UnionIssues);
        let expanded: Vec<Expanded> = std::mem::take(&mut map.items)
            .into_par_iter()
            .enumerate()
            .map(|(row, item)| {
                let mut issues = UnionIssues::default();
                let result = match unions.get(&row) {
                    Some(u) => expand_union_with_issues(&item, u, &assets, &mut issues)
                        .ok_or_else(|| (rbx_map::unions::with_stand_ins(item, &u.stand_ins), !u.stand_ins.is_empty())),
                    None => Err((vec![item], false)),
                };
                (result, issues)
            })
            .collect();
        drop(unions);
        let mut csg_issues = UnionIssues::default();
        for (_, issues) in &expanded {
            csg_issues.merge(issues);
        }
        let rebuilt = expanded.iter().filter(|(e, _)| e.is_ok()).count();
        let given: Vec<usize> = expanded
            .iter()
            .filter_map(|(e, _)| match e {
                Err((rows, true)) => Some(rows.len() - 1),
                _ => None,
            })
            .collect();
        map.items = expanded
            .into_iter()
            .flat_map(|(e, _)| match e {
                Ok(parts) => parts,
                Err((rows, _)) => rows,
            })
            .collect();
        note_stand_ins(&mut map, given.len(), given.iter().sum());
        (map, rebuilt, csg_issues)
    })
    .await
    .map_err(|e| format!("rebuilding unions failed: {e}"))?;
    let mut map = map;
    report.rebuilt = rebuilt;
    map.exported_parts = map.items.len();
    map.unions.clear(); // row numbers no longer apply

    let boxed = map.issue_counts.remove("union_box").unwrap_or(0);
    if boxed > report.rebuilt {
        map.issue_counts.insert("union_box".into(), boxed - report.rebuilt);
    }
    if report.rebuilt > 0 {
        // Added to those rebuilt from the map itself (see `rbx_map::unions::expand_embedded`).
        *map.issue_counts.entry("union_rebuilt".into()).or_insert(0) += report.rebuilt;
    }
    // Post-fetch nested issues, deduplicated per union row. Fixed keys only.
    for (key, count) in csg_issues.counts() {
        *map.issue_counts.entry(key).or_insert(0) += count;
    }
    Ok((map, report))
}

/// Count the unions left boxes that got boxes standing in for their
/// collision shape, and those boxes (see `rbx_map::unions::with_stand_ins`).
fn note_stand_ins(map: &mut MapData, unions: usize, boxes: usize) {
    if unions > 0 {
        *map.issue_counts.entry("union_shape_colliders".into()).or_insert(0) += unions;
        *map.issue_counts.entry("shape_collider_boxes".into()).or_insert(0) += boxes;
    }
}

/// Download and parse every union asset the map needs, nested ones included.
/// `embedded` are unions whose parts are already in the place file: they are
/// seeded as local assets (no request) but their nested ids still join the
/// fetch rounds. Nothing here logs or retains the key beyond the requests.
async fn fetch_all(
    config: &Config,
    key: Option<&str>,
    map: &MapData,
    embedded: &HashMap<String, UnionAsset>,
    report: &mut Report,
    progress: &Progress,
) -> HashMap<String, UnionAsset> {
    let mut assets: HashMap<String, UnionAsset> = embedded.clone();
    let mut seen: HashSet<String> = assets.keys().cloned().collect();
    let Some(key) = key else {
        // No key: only embedded unions can be rebuilt; every other box stays.
        return assets;
    };
    // Deterministic order: map rows first, then local assets by id.
    // `HashMap::values()` has no stable order, and synthetic ids are local
    // only — never hand one to `fetch`. Nested ids are collected while
    // parsing, before eager resolution can flatten them away (see
    // `rbx_map::unions::negate_parts`).
    let mut pending: Vec<String> = {
        let mut queued = HashSet::new();
        let mut pending = Vec::new();
        let mut queue = |id: String| {
            if !is_embedded_asset_id(&id) && queued.insert(id.clone()) {
                pending.push(id);
            }
        };
        for u in &map.unions {
            queue(u.asset_id.clone());
        }
        let mut ids: Vec<&String> = embedded.keys().collect();
        ids.sort();
        for id in ids {
            for nested in embedded[id].nested_ids() {
                queue(nested);
            }
        }
        pending
    };
    // Two clients with different redirect policies. reqwest forwards custom
    // headers across redirects, so the credentialed metadata request must not
    // follow one; the signed download URL is followed with a client that
    // carries no key at all.
    let api_client = match Client::builder()
        .timeout(Duration::from_secs(60))
        .redirect(reqwest::redirect::Policy::none())
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            report.error = Some(e.to_string());
            return assets;
        }
    };
    let client = match Client::builder()
        .timeout(Duration::from_secs(60))
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(Arc::new(crate::commands::upload_url::PublicOnly))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            report.error = Some(e.to_string());
            return assets;
        }
    };
    // The signed download URL carries no key, but it is still attacker-shaped
    // (a redirect hop or a hostile delivery response could name any host), so
    // production follows no redirects and resolves only public addresses.
    // Tests run their asset servers on loopback, which that policy refuses.
    #[cfg(test)]
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or(client);
    let cache = config.asset_cache_dir.join("unions");
    let _ = tokio::fs::create_dir_all(&cache).await;
    let key = Arc::new(key.to_string());
    while !pending.is_empty() {
        let mut new: Vec<String> = pending
            .drain(..)
            .filter(|id| !is_embedded_asset_id(id) && seen.insert(id.clone()))
            .collect();
        // Assets finish in parallel; sort so the next round is reproducible.
        new.sort();
        if new.is_empty() {
            continue;
        }
        // Nested unions are found as their parents come in: a round each.
        let counter = progress.counter("Getting unions from Roblox", new.len());
        // Only a handful of tasks and parsed assets stay live at once. A map
        // with hundreds of unions used to spawn them all together, holding
        // every downloaded asset in memory until the whole round finished.
        for chunk in new.chunks(PARALLEL) {
            let mut tasks = tokio::task::JoinSet::new();
            for id in chunk {
                let (api_client, client, key, cache) =
                    (api_client.clone(), client.clone(), key.clone(), cache.clone());
                let id = id.clone();
                tasks.spawn(async move {
                    let result = fetch(&api_client, &client, key.as_str(), &cache, &id).await;
                    (id, result)
                });
            }
            while let Some(done) = tasks.join_next().await {
                counter.tick();
                let Ok((id, result)) = done else { continue };
                match result {
                    Ok(fetched) => {
                        if fetched.cache == CacheState::Refetched {
                            note_refetch(report, &id);
                        }
                        let asset = fetched.asset;
                        pending.extend(asset.nested_ids().into_iter().filter(|id| !is_embedded_asset_id(id)));
                        if let Some(problem) = &asset.mesh_problem {
                            report.unreadable_shapes += 1;
                            report.shape_problem.get_or_insert_with(|| format!("asset {id}: {problem}"));
                        }
                        assets.insert(id, asset);
                    }
                    Err(error) => {
                        // Local cache state is reported separately from the
                        // network failure, with fixed text and a numeric id.
                        if error.cache_refetch_failed {
                            note_refetch_failed(report, &id);
                        }
                        if error.message.ends_with(rbx_map::unions::LEGACY_UNION) {
                            report.legacy_assets += 1;
                        } else {
                            report.failed_assets += 1;
                            report.error.get_or_insert(error.message);
                        }
                    }
                }
            }
        }
    }
    assets
}

/// A parse failure that means "old-style union", not corruption. Such an
/// entry is real: it stays a box and is reported as legacy, never refetched.
fn is_legacy_parse_error(error: &str) -> bool {
    error.starts_with("old-style union:")
}

fn bump_refetch(report: &mut Report, id: &str) {
    report.cache_refetched += 1;
    report.cache_refetch_id.get_or_insert_with(|| id.to_string());
}

/// A corrupt entry was refetched successfully. Fixed text plus a numeric id
/// only: no path, URL, key or child error text is echoed.
fn note_refetch(report: &mut Report, id: &str) {
    eprintln!(
        "union asset {id}: cache entry is invalid; refetched for this map, \
         existing entry left untouched and will be refetched again"
    );
    bump_refetch(report, id);
}

/// Same entry, but the refetch failed. This takes no error argument, so it
/// cannot leak a signed URL or a credential carried by the underlying error.
fn note_refetch_failed(report: &mut Report, id: &str) {
    eprintln!(
        "union asset {id}: cache entry is invalid and the refetch failed; \
         existing entry left untouched and will be retried next time"
    );
    bump_refetch(report, id);
}

/// Cheap first check for a Roblox model. A `<roblox` prefix is *not* enough to
/// trust an entry: the authoritative check is a real parse (see
/// [`cached_union`] and [`fetch_with`]), because a truncated file keeps the
/// prefix and would otherwise poison every later map.
fn valid_union_bytes(bytes: &[u8]) -> bool {
    bytes.starts_with(b"<roblox")
}

/// Why the cache was consulted, for diagnostics only.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CacheState {
    /// A valid entry was used; no request was made.
    Valid,
    /// No entry was present; a fresh one was installed when possible.
    Absent,
    /// A corrupt entry was present but preserved; the asset was fetched again.
    Refetched,
}

/// A union asset for the current conversion.
#[derive(Debug)]
struct Fetched {
    asset: UnionAsset,
    cache: CacheState,
}

/// A failed fetch. `cache_refetch_failed` is set only when an invalid cache
/// entry forced the attempt and is still on disk, so the caller can report
/// that the same fetch will be retried next run.
#[derive(Debug)]
struct FetchError {
    message: String,
    cache_refetch_failed: bool,
}

/// What an on-disk cache entry turned out to be.
enum CachedUnion {
    Valid(UnionAsset),
    /// Old-style union: a real entry that cannot be rebuilt. Report it as
    /// legacy and leave it alone, exactly as before parse-based validation.
    Legacy(String),
    /// Present but not a usable union asset: preserve it and refetch.
    Corrupt,
    Absent,
}

/// One asset, from the shared cache or downloaded (and then cached).
///
/// The cache is keyed only by Roblox asset id, so an entry installed by
/// another session is reused as-is and never replaced blindly. `api_client`
/// never follows redirects, so `x-api-key` cannot be forwarded to another
/// host; `download_client` follows the signed location but carries no key.
async fn fetch(
    api_client: &Client,
    download_client: &Client,
    key: &str,
    cache: &Path,
    id: &str,
) -> Result<Fetched, FetchError> {
    fetch_to(api_client, download_client, key, DELIVERY, cache, id).await
}

/// Check an asset delivery `location` before it is fetched: HTTPS only, and a
/// public host when the URL names an address literal. Hostnames are checked at
/// connect time by the public-only DNS resolver both asset clients use.
///
/// The `location` comes from Roblox's authenticated API, but a redirect hop or
/// a compromised delivery response must not be able to aim the bot at an
/// internal service (see the SSRF findings).
pub(crate) fn validate_asset_location(raw: &str) -> Result<reqwest::Url, String> {
    let url =
        reqwest::Url::parse(raw).map_err(|_| "asset delivery returned an invalid location".to_string())?;
    // A test harness serves assets on loopback over plain HTTP; production
    // delivery is always HTTPS, and anything else is refused there.
    let testing = cfg!(test);
    if url.scheme() != "https" && !(testing && url.scheme() == "http") {
        return Err("asset delivery returned a non-HTTPS location".into());
    }
    if testing {
        return Ok(url);
    }
    match url.host() {
        Some(url::Host::Ipv4(ip)) if !crate::commands::upload_url::is_public(std::net::IpAddr::V4(ip)) => {
            Err("asset delivery returned a private location".into())
        }
        Some(url::Host::Ipv6(ip)) if !crate::commands::upload_url::is_public(std::net::IpAddr::V6(ip)) => {
            Err("asset delivery returned a private location".into())
        }
        Some(_) => Ok(url),
        None => Err("asset delivery returned a location with no host".into()),
    }
}

/// [`fetch`] with an overridable metadata base, so a local two-listener test
/// can exercise the redirect boundary without a real key or network egress.
async fn fetch_to(
    api_client: &Client,
    download_client: &Client,
    key: &str,
    api: &str,
    cache: &Path,
    id: &str,
) -> Result<Fetched, FetchError> {
    if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(FetchError {
            message: format!("asset {id}: invalid id"),
            cache_refetch_failed: false,
        });
    }
    let download = async {
        let body = request(api_client.get(format!("{api}/{id}")).header("x-api-key", key), id).await?;
        let location = serde_json::from_slice::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| v["location"].as_str().map(str::to_string))
            .ok_or_else(|| format!("asset {id}: no download location"))?;
        let location = validate_asset_location(&location).map_err(|why| format!("asset {id}: {why}"))?;
        request(download_client.get(location), id).await
    };
    fetch_with(cache, id, download).await
}

/// Cache validation and repair with the download supplied by the caller, so
/// offline tests exercise the same path without a client, network or key.
/// `bytes_from_network` is awaited only when no valid cache entry exists.
async fn fetch_with<F>(cache: &Path, id: &str, bytes_from_network: F) -> Result<Fetched, FetchError>
where
    F: std::future::Future<Output = Result<Vec<u8>, String>>,
{
    let path: PathBuf = cache.join(format!("{id}.rbxm"));
    match cached_union(&path).await {
        CachedUnion::Valid(asset) => return Ok(Fetched { asset, cache: CacheState::Valid }),
        // An old-style union is not corruption. Keep the old box-and-report
        // behaviour instead of refetching an asset that cannot be rebuilt.
        CachedUnion::Legacy(message) => {
            return Err(FetchError { message, cache_refetch_failed: false });
        }
        CachedUnion::Corrupt | CachedUnion::Absent => {}
    }
    // A corrupt entry is preserved, never deleted: another session may own
    // it, and a fresh copy cannot safely replace it.
    let had_entry = path.exists();
    let bytes = bytes_from_network
        .await
        .map_err(|message| FetchError { message, cache_refetch_failed: had_entry })?;
    if !valid_union_bytes(&bytes) {
        return Err(FetchError {
            message: format!("asset {id}: not a Roblox model"),
            cache_refetch_failed: had_entry,
        });
    }
    let asset = parse_union_asset(&bytes).map_err(|e| FetchError {
        message: format!("asset {id}: {e}"),
        cache_refetch_failed: had_entry,
    })?;
    if !had_entry {
        // A valid entry installed by a concurrent writer wins; never replace.
        let _ = crate::storage::write_cache_if_absent(&path, &bytes).await;
    }
    Ok(Fetched {
        asset,
        cache: if had_entry { CacheState::Refetched } else { CacheState::Absent },
    })
}

/// Only a fully parseable model is a usable cache entry. A `<roblox` prefix
/// alone lets a truncated file poison every later map. Old-style unions are
/// classified separately: they are not corruption and are never refetched.
async fn cached_union(path: &Path) -> CachedUnion {
    let bytes = match tokio::fs::read(path).await {
        Ok(bytes) => bytes,
        Err(_) => return if path.exists() { CachedUnion::Corrupt } else { CachedUnion::Absent },
    };
    match parse_union_asset(&bytes) {
        Ok(asset) => CachedUnion::Valid(asset),
        Err(error) => {
            let message = error.to_string();
            if is_legacy_parse_error(&message) {
                CachedUnion::Legacy(message)
            } else {
                CachedUnion::Corrupt
            }
        }
    }
}

/// Send a request, retrying rate limits and server errors with backoff.
/// How long to wait before trying a rate-limited or failed request again:
/// what Roblox's `Retry-After` asks (at most a minute), else `delay`.
pub(crate) fn wait_for(response: &reqwest::Response, delay: Duration) -> Duration {
    response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok()?.trim().parse::<u64>().ok())
        .map_or(delay, |secs| Duration::from_secs(secs.min(60)).max(delay))
}

pub(crate) fn request_error(id: &str, error: &reqwest::Error) -> String {
    let reason = if error.is_timeout() {
        "request timed out"
    } else if error.is_connect() {
        "connection failed"
    } else {
        "request failed"
    };
    format!("asset {id}: {reason}")
}

pub(crate) async fn request(builder: reqwest::RequestBuilder, id: &str) -> Result<Vec<u8>, String> {
    let mut delay = Duration::from_secs(1);
    for attempt in 1..=ATTEMPTS {
        let Some(req) = builder.try_clone() else { break };
        let response = match req.send().await {
            Ok(response) => response,
            // A dropped connection or a timeout: once more (not every time,
            // so a map uploaded while Roblox can't be reached isn't held up).
            Err(_) if attempt == 1 => {
                tokio::time::sleep(delay).await;
                delay *= 2;
                continue;
            }
            Err(e) => return Err(request_error(id, &e)),
        };
        let status = response.status();
        if (status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()) && attempt < ATTEMPTS {
            tokio::time::sleep(wait_for(&response, delay)).await;
            delay *= 2;
            continue;
        }
        if !status.is_success() {
            let hint = if status == StatusCode::FORBIDDEN {
                " (does ROBLOX_API_KEY have the Legacy Asset permission?)"
            } else {
                ""
            };
            return Err(format!("asset {id}: HTTP {status}{hint}"));
        }
        return response.bytes().await.map(|b| b.to_vec()).map_err(|e| request_error(id, &e));
    }
    Err(format!("asset {id}: gave up after retries"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_cache(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "scprp-union-cache-{tag}-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        crate::storage::private_dir_all(&dir).unwrap();
        dir
    }

    /// A minimal, fully parseable `PartOperationAsset` in the XML form Open
    /// Cloud delivers. `size` gives race tests two distinct valid payloads.
    /// No network, key or credentials are involved in any of these tests.
    fn union_asset_bytes(size: u8) -> Vec<u8> {
        let inner = format!(
            r#"<roblox version="4"><Item class="Part" referent="P"><Properties><CoordinateFrame name="CFrame"><X>0</X><Y>0</Y><Z>0</Z><R00>1</R00><R01>0</R01><R02>0</R02><R10>0</R10><R11>1</R11><R12>0</R12><R20>0</R20><R21>0</R21><R22>1</R22></CoordinateFrame><Vector3 name="Size"><X>{size}</X><Y>1</Y><Z>{size}</Z></Vector3></Properties></Item></roblox>"#
        );
        let escaped = inner.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
        format!(
            r#"<roblox version="4"><Item class="PartOperationAsset" referent="A"><Properties><string name="ChildData">{escaped}</string></Properties></Item></roblox>"#
        )
        .into_bytes()
    }

    const CORRUPT_PREFIX: &[u8] = b"<roblox version=\"4\"><Item class=\"Part\"";

    #[tokio::test]
    async fn a_validated_union_cache_entry_is_reused() {
        let dir = scratch_cache("validated");
        let path = dir.join("123.rbxm");
        assert!(matches!(cached_union(&path).await, CachedUnion::Absent));
        let good = union_asset_bytes(2);
        crate::storage::write_cache_if_absent(&path, &good).await.unwrap();
        assert!(matches!(cached_union(&path).await, CachedUnion::Valid(_)));
        // A second writer must not replace the entry another job installed.
        crate::storage::write_cache_if_absent(&path, &union_asset_bytes(4)).await.unwrap();
        assert_eq!(tokio::fs::read(&path).await.unwrap(), good);
        // A prefix alone, or a foreign entry, is never served from the cache.
        std::fs::write(&path, CORRUPT_PREFIX).unwrap();
        assert!(matches!(cached_union(&path).await, CachedUnion::Corrupt));
        std::fs::write(&path, b"partial").unwrap();
        assert!(matches!(cached_union(&path).await, CachedUnion::Corrupt));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn truncated_prefix_cache_is_refetched_without_blocking_the_current_conversion() {
        let dir = scratch_cache("truncated-prefix");
        let path = dir.join("123.rbxm");
        std::fs::write(&path, CORRUPT_PREFIX).unwrap();
        assert!(matches!(cached_union(&path).await, CachedUnion::Corrupt), "a prefix is not a valid cache entry");

        let fetched = fetch_with(&dir, "123", async { Ok(union_asset_bytes(2)) })
            .await
            .unwrap();
        assert_eq!(fetched.cache, CacheState::Refetched, "the refetch must be reported");
        assert_eq!(fetched.asset.parts.len(), 1);
        assert_eq!(fetched.asset.parts[0].size, [2.0, 1.0, 2.0]);
        // Preservation invariant: the existing user cache entry is untouched.
        assert_eq!(tokio::fs::read(&path).await.unwrap(), CORRUPT_PREFIX);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn valid_cache_entry_is_used_without_a_download() {
        let dir = scratch_cache("valid-preserve");
        let path = dir.join("123.rbxm");
        let good = union_asset_bytes(2);
        crate::storage::write_cache_if_absent(&path, &good).await.unwrap();
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = calls.clone();
        let fetched = fetch_with(&dir, "123", async move {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err("the download path must not run for a valid cache entry".into())
        })
        .await
        .unwrap();
        assert_eq!(fetched.cache, CacheState::Valid);
        assert_eq!(fetched.asset.parts.len(), 1);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(tokio::fs::read(&path).await.unwrap(), good);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn concurrent_refetches_keep_the_corrupt_entry_and_serve_their_own_bytes() {
        let dir = scratch_cache("race-corrupt");
        let path = dir.join("123.rbxm");
        std::fs::write(&path, CORRUPT_PREFIX).unwrap();
        let (a, b) = (union_asset_bytes(2), union_asset_bytes(4));
        let (fa, fb) = tokio::join!(
            fetch_with(&dir, "123", async { Ok(a.clone()) }),
            fetch_with(&dir, "123", async { Ok(b.clone()) }),
        );
        let (fa, fb) = (fa.unwrap(), fb.unwrap());
        assert_eq!(fa.cache, CacheState::Refetched);
        assert_eq!(fb.cache, CacheState::Refetched);
        // Neither conversion is blocked by the other's bytes or the bad entry.
        assert_eq!(fa.asset.parts[0].size, [2.0, 1.0, 2.0]);
        assert_eq!(fb.asset.parts[0].size, [4.0, 1.0, 4.0]);
        assert_eq!(tokio::fs::read(&path).await.unwrap(), CORRUPT_PREFIX);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn concurrent_first_writes_keep_one_valid_entry() {
        let dir = scratch_cache("race-fresh");
        let path = dir.join("123.rbxm");
        let (a, b) = (union_asset_bytes(2), union_asset_bytes(4));
        let (fa, fb) = tokio::join!(
            fetch_with(&dir, "123", async { Ok(a.clone()) }),
            fetch_with(&dir, "123", async { Ok(b.clone()) }),
        );
        fa.unwrap();
        fb.unwrap();
        let on_disk = tokio::fs::read(&path).await.unwrap();
        assert!(on_disk == a || on_disk == b, "one complete entry must win");
        assert!(matches!(cached_union(&path).await, CachedUnion::Valid(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn unparseable_download_is_not_cached() {
        let dir = scratch_cache("bad-download");
        let path = dir.join("123.rbxm");
        let err = fetch_with(&dir, "123", async { Ok(CORRUPT_PREFIX.to_vec()) })
            .await
            .unwrap_err();
        assert!(err.message.contains("asset 123"), "{err:?}");
        assert!(!err.cache_refetch_failed, "there was no cache entry to repair");
        assert!(!path.exists(), "a bad download must not poison the cache");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn repeated_refetch_is_recorded_explicitly() {
        let mut report = Report::default();
        note_refetch(&mut report, "123");
        note_refetch_failed(&mut report, "456");
        assert_eq!(report.cache_refetched, 2);
        assert_eq!(report.cache_refetch_id.as_deref(), Some("123"));
    }

    /// `CSGK...` parts with no MeshData are a real old-style union, not a
    /// corrupt entry. Keep the old box-and-report behaviour: no refetch.
    const LEGACY_ASSET: &[u8] = br#"<roblox version="4"><Item class="PartOperationAsset" referent="A"><Properties><string name="ChildData">CSGKda749d54d3d1aada076c09c388329eb9</string></Properties></Item></roblox>"#;

    #[tokio::test]
    async fn legacy_cache_entry_is_kept_and_reported_without_a_request() {
        let dir = scratch_cache("legacy-cache");
        let path = dir.join("123.rbxm");
        std::fs::write(&path, LEGACY_ASSET).unwrap();
        assert!(matches!(cached_union(&path).await, CachedUnion::Legacy(_)));

        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = calls.clone();
        let err = fetch_with(&dir, "123", async move {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err("the download path must not run for a legacy cache entry".into())
        })
        .await
        .unwrap_err();
        assert!(err.message.ends_with(rbx_map::unions::LEGACY_UNION), "{err:?}");
        assert!(!err.cache_refetch_failed, "legacy is not corruption");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(tokio::fs::read(&path).await.unwrap(), LEGACY_ASSET);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_failed_refetch_is_flagged_without_echoing_the_error() {
        let dir = scratch_cache("failed-refetch");
        let path = dir.join("123.rbxm");
        std::fs::write(&path, CORRUPT_PREFIX).unwrap();
        // The underlying error must stay out of cache diagnostics: only the
        // fixed line and numeric id may be emitted for a failed repair.
        let secretish = "https://roblox.example/signed?key=SECRET-TOKEN";
        let err = fetch_with(&dir, "123", async move { Err(secretish.into()) })
            .await
            .unwrap_err();
        assert!(err.cache_refetch_failed, "the corrupt entry forced this fetch");
        assert_eq!(err.message, secretish);
        assert_eq!(tokio::fs::read(&path).await.unwrap(), CORRUPT_PREFIX);
        let mut report = Report::default();
        note_refetch_failed(&mut report, "123");
        assert_eq!(report.cache_refetched, 1);
        assert_eq!(report.cache_refetch_id.as_deref(), Some("123"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_legacy_download_is_not_written_to_cache() {
        let dir = scratch_cache("legacy-download");
        let path = dir.join("123.rbxm");
        let err = fetch_with(&dir, "123", async { Ok(LEGACY_ASSET.to_vec()) })
            .await
            .unwrap_err();
        assert!(err.message.ends_with(rbx_map::unions::LEGACY_UNION), "{err:?}");
        assert!(!err.cache_refetch_failed, "there was no cache entry to repair");
        assert!(!path.exists(), "a union that cannot be rebuilt is not cached");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A local listener stands in for one host. Two of them model the
    /// credentialed metadata host and the signed download host.
    async fn listener(router: axum::Router) -> (u16, tokio::task::JoinHandle<()>) {
        let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = tcp.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            axum::serve(tcp, router).await.unwrap();
        });
        (port, task)
    }

    #[tokio::test]
    async fn a_307_from_the_metadata_host_never_carries_the_key_to_another_host() {
        const FAKE_KEY: &str = "FAKE-KEY-DO-NOT-FORWARD";
        let seen = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

        // The second host records whether the credential arrived there.
        let landed_seen = seen.clone();
        let landed = axum::Router::new().route(
            "/landed",
            axum::routing::get(move |headers: axum::http::HeaderMap| {
                let seen = landed_seen.clone();
                async move {
                    if headers.contains_key("x-api-key") {
                        seen.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    "landed"
                }
            }),
        );
        let (other_port, other_task) = listener(landed).await;

        // The metadata host redirects every request to the other host.
        let redirect = axum::Router::new().route(
            "/123",
            axum::routing::get(move || {
                let location = format!("http://127.0.0.1:{other_port}/landed");
                async move {
                    (
                        axum::http::StatusCode::TEMPORARY_REDIRECT,
                        [(axum::http::header::LOCATION, location)],
                    )
                }
            }),
        );
        let (api_port, api_task) = listener(redirect).await;

        // Prove the test would catch a leak: the default client forwards the
        // fake key on the cross-host redirect. No real credential is used.
        let default_client = Client::builder().build().unwrap();
        let _ = request(
            default_client
                .get(format!("http://127.0.0.1:{api_port}/123"))
                .header("x-api-key", FAKE_KEY),
            "123",
        )
        .await;
        assert!(
            seen.load(std::sync::atomic::Ordering::SeqCst),
            "test setup must show that a default client forwards the key"
        );

        seen.store(false, std::sync::atomic::Ordering::SeqCst);
        let dir = scratch_cache("redirect-no-leak");
        let api_client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let download_client = Client::builder().build().unwrap();
        let err = fetch_to(
            &api_client,
            &download_client,
            FAKE_KEY,
            &format!("http://127.0.0.1:{api_port}"),
            &dir,
            "123",
        )
        .await
        .unwrap_err();
        assert!(err.message.contains("307"), "{err:?}");
        assert!(!err.message.contains(FAKE_KEY), "{err:?}");
        assert!(
            !seen.load(std::sync::atomic::Ordering::SeqCst),
            "x-api-key reached the other host"
        );
        assert!(!dir.join("123.rbxm").exists());
        api_task.abort();
        other_task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_signed_download_redirect_is_not_followed() {
        let seen = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let asset = union_asset_bytes(2);
        let target_seen = seen.clone();
        let target_asset = asset.clone();
        let target = axum::Router::new()
            .route(
                "/redirect",
                axum::routing::get(|| async {
                    (
                        axum::http::StatusCode::TEMPORARY_REDIRECT,
                        [(axum::http::header::LOCATION, "/final")],
                    )
                }),
            )
            .route(
                "/final",
                axum::routing::get(move |headers: axum::http::HeaderMap| {
                    let seen = target_seen.clone();
                    let body = target_asset.clone();
                    async move {
                        if headers.contains_key("x-api-key") {
                            seen.store(true, std::sync::atomic::Ordering::SeqCst);
                        }
                        body
                    }
                }),
            );
        let (target_port, target_task) = listener(target).await;

        let metadata = axum::Router::new().route(
            "/123",
            axum::routing::get(move || {
                let location = format!("http://127.0.0.1:{target_port}/redirect");
                async move { axum::Json(serde_json::json!({ "location": location })) }
            }),
        );
        let (api_port, api_task) = listener(metadata).await;

        let dir = scratch_cache("signed-redirect");
        let api_client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        // The download leg no longer follows redirects, so the location names
        // the final URL directly. Hostnames resolve through the public-only
        // resolver in `fetch_all`, so a local address literal is tested here.
        let download_client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let result = fetch_to(
            &api_client,
            &download_client,
            "FAKE-KEY",
            &format!("http://127.0.0.1:{api_port}"),
            &dir,
            "123",
        )
        .await;
        let error = result.expect_err("a signed download redirect must not be followed");
        assert!(error.message.contains("307") || error.message.contains("HTTP"), "{error:?}");
        assert!(
            !seen.load(std::sync::atomic::Ordering::SeqCst),
            "the redirect target must not be contacted"
        );
        assert!(!dir.join("123.rbxm").exists());
        api_task.abort();
        target_task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The whole offline path: an embedded union is rebuilt from bytes in the
    /// place file even with no key, while a union that needs a download stays
    /// a box. No network call, no credential in the config.
    #[tokio::test]
    async fn embedded_unions_rebuild_offline_and_nested_ids_are_discovered() {
        let cf = r#"<CoordinateFrame name="CFrame"><X>0</X><Y>0</Y><Z>0</Z><R00>1</R00><R01>0</R01><R02>0</R02><R10>0</R10><R11>1</R11><R12>0</R12><R20>0</R20><R21>0</R21><R22>1</R22></CoordinateFrame>"#;
        let inner = format!(
            r#"<roblox version="4"><Item class="Part" referent="P"><Properties>
  {cf}
  <Vector3 name="Size"><X>3</X><Y>1</Y><Z>3</Z></Vector3>
</Properties></Item>
<Item class="UnionOperation" referent="N"><Properties>
  {cf}
  <Vector3 name="Size"><X>1</X><Y>1</Y><Z>1</Z></Vector3>
  <Vector3 name="InitialSize"><X>1</X><Y>1</Y><Z>1</Z></Vector3>
  <Content name="AssetId"><url>rbxassetid://77</url></Content>
</Properties></Item></roblox>"#
        );
        let escaped = inner.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
        let xml = format!(
            r#"<roblox version="4"><Item class="Folder" referent="Map"><Properties><string name="Name">Map</string></Properties>
  <Item class="UnionOperation" referent="E"><Properties>
    <string name="Name">Embedded</string>
    {cf}
    <Vector3 name="Size"><X>6</X><Y>2</Y><Z>6</Z></Vector3>
    <Vector3 name="InitialSize"><X>6</X><Y>2</Y><Z>6</Z></Vector3>
    <string name="ChildData">{escaped}</string>
  </Properties></Item>
  <Item class="UnionOperation" referent="D"><Properties>
    <string name="Name">Downloaded</string>
    {cf}
    <Vector3 name="Size"><X>4</X><Y>2</Y><Z>4</Z></Vector3>
    <Vector3 name="InitialSize"><X>4</X><Y>2</Y><Z>4</Z></Vector3>
    <Content name="AssetId"><url>rbxassetid://999</url></Content>
  </Properties></Item>
</Item></roblox>"#
        );
        let map = rbx_map::load(xml.as_bytes(), Some("Map"), Default::default(), Default::default()).unwrap();
        assert_eq!(map.unions.len(), 2);
        let discovered = map.embedded_unions.values().flat_map(|a| a.nested_ids()).collect::<Vec<_>>();
        assert_eq!(discovered, vec!["77".to_string()]);

        let dir = std::env::temp_dir().join(format!(
            "scprp-union-rebuild-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let config = crate::config::Config {
            data_dir: dir.clone(),
            asset_cache_dir: dir.clone(),
            roblox_api_key: None,
            ..crate::terrain_assets::tests::config(dir.clone())
        };
        let (map, report) = rebuild(&config, map, &Progress::default()).await.unwrap();
        assert!(report.off);
        assert_eq!(report.rebuilt, 1, "{report:?}");
        assert_eq!(report.failed_assets, 0);
        let names: Vec<&str> = map.items.iter().map(|r| r[0].as_str().unwrap()).collect();
        assert!(names.contains(&"Embedded"), "{names:?}");
        // The embedded union's parts came through, not its box.
        assert!(map.items.iter().any(|r| r[0] == "Embedded" && r[3] == serde_json::json!([3.0, 1.0, 3.0])));
        // The downloaded union stayed a box: no key, no asset.
        assert!(map.items.iter().any(|r| r[0] == "Downloaded" && r[1] == serde_json::json!("Part")));
        assert!(map.unions.is_empty());
        // The embedded union's nested asset ("77") was never downloaded:
        // one affected union, one unresolved counter. The downloaded box is
        // not a nested failure and adds nothing.
        assert_eq!(map.issue_counts.get("union_nested_unresolved"), Some(&1), "{:?}", map.issue_counts);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two unions sharing one missing nested asset: counted per union, once.
    #[tokio::test]
    async fn shared_missing_nested_asset_counts_once_per_union() {
        let cf = r#"<CoordinateFrame name="CFrame"><X>0</X><Y>0</Y><Z>0</Z><R00>1</R00><R01>0</R01><R02>0</R02><R10>0</R10><R11>1</R11><R12>0</R12><R20>0</R20><R21>0</R21><R22>1</R22></CoordinateFrame>"#;
        let inner = format!(
            r#"<roblox version="4"><Item class="UnionOperation" referent="N"><Properties>
  {cf}
  <Vector3 name="Size"><X>1</X><Y>1</Y><Z>1</Z></Vector3>
  <Vector3 name="InitialSize"><X>1</X><Y>1</Y><Z>1</Z></Vector3>
  <Content name="AssetId"><url>rbxassetid://77</url></Content>
</Properties></Item></roblox>"#
        );
        let escaped = inner.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
        let union = |name: &str| {
            format!(
                r#"<Item class="UnionOperation" referent="{name}"><Properties>
  <string name="Name">{name}</string>
  {cf}
  <Vector3 name="Size"><X>6</X><Y>2</Y><Z>6</Z></Vector3>
  <Vector3 name="InitialSize"><X>6</X><Y>2</Y><Z>6</Z></Vector3>
  <string name="ChildData">{escaped}</string>
</Properties></Item>"#
            )
        };
        let xml = format!(
            r#"<roblox version="4"><Item class="Folder" referent="Map"><Properties><string name="Name">Map</string></Properties>
  {}
  {}
</Item></roblox>"#,
            union("First"),
            union("Second")
        );
        let map = rbx_map::load(xml.as_bytes(), Some("Map"), Default::default(), Default::default()).unwrap();
        assert_eq!(map.unions.len(), 2);
        assert_eq!(map.embedded_unions.values().flat_map(|a| a.nested_ids()).collect::<Vec<_>>(), vec!["77".to_string(), "77".to_string()]);

        let dir = std::env::temp_dir().join(format!(
            "scprp-union-counter-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let config = crate::config::Config {
            data_dir: dir.clone(),
            asset_cache_dir: dir.clone(),
            roblox_api_key: None,
            ..crate::terrain_assets::tests::config(dir.clone())
        };
        let (map, report) = rebuild(&config, map, &Progress::default()).await.unwrap();
        assert!(report.off);
        assert_eq!(map.issue_counts.get("union_nested_unresolved"), Some(&2), "{:?}", map.issue_counts);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Reference place: rebuilding without a key leaves exactly 273 unions
    /// with an unresolved nested asset (452342536).
    #[tokio::test]
    async fn reference_map_rebuild_reports_273_unresolved_nested_unions() {
        let Some(path) = std::env::var_os("MAP").map(std::path::PathBuf::from) else {
            eprintln!("set MAP to a reference map file, skipping");
            return;
        };
        let Ok(bytes) = std::fs::read(&path) else {
            eprintln!("reference map not present at {}, skipping", path.display());
            return;
        };
        let map = rbx_map::load(&bytes, None, Default::default(), Default::default()).unwrap();
        assert_eq!(map.unions.len(), 1115);
        let dir = std::env::temp_dir().join(format!(
            "scprp-union-reference-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let config = crate::config::Config {
            data_dir: dir.clone(),
            asset_cache_dir: dir.clone(),
            roblox_api_key: None,
            ..crate::terrain_assets::tests::config(dir.clone())
        };
        let (map, report) = rebuild(&config, map, &Progress::default()).await.unwrap();
        assert!(report.off);
        assert_eq!(map.issue_counts.get("union_nested_unresolved"), Some(&273), "{:?}", map.issue_counts);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
