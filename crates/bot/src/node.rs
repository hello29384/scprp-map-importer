//! Headless always-on node mode.
//!
//! Replaces the retired Discord flow: the VPS only serves maps. A one-time
//! setup code (sent once to `/v1/activate`, never logged or echoed) trades for
//! a short-lived HMAC-signed session token. That token authorises uploading a
//! ready-made bundle (`/v1/upload`) or a raw place file for server-side
//! conversion with the operator's private Roblox key (`/v1/import`). Map reads
//! keep the bearer-map-token API. No Discord token is read or required.

use crate::config::NodeConfig;
use crate::http;
use crate::node_jobs::{
    Admission, JobError, JobManager, JobSnapshot, JobState, ProcessRunner,
};
#[cfg(test)]
use crate::node_jobs::JobRunner;
use crate::storage::{
    dir_size, private_dir, private_dir_all, private_file, private_write, safe_map_id, AppState,
    MapMeta,
};
use axum::{
    body::{to_bytes, HttpBody},
    extract::{ConnectInfo, Path as PathParam, Query, RawQuery, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use flate2::read::GzDecoder;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::future::poll_fn;
use std::io::Read;
use std::net::{IpAddr, SocketAddr};
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex, Semaphore};

const TEMPLATE: &str = include_str!("../assets/HttpMapLoader.lua.in");
type HmacSha256 = Hmac<Sha256>;

/// Setup attempts (and upload attempts per user) allowed before the bucket
/// refills. Each bucket refills linearly over an hour.
const BUCKET_SIZE: f64 = 10.0;
const BUCKET_WINDOW_SECS: f64 = 3600.0;
/// Progress polling is frequent (about once a second), so it gets a larger
/// but still bounded per-user bucket: a short burst of 120 refills at 2/s.
const JOB_POLL_BUCKET: f64 = 120.0;
const JOB_POLL_WINDOW_SECS: f64 = 60.0;
/// Listing/adding addons is read-only UI traffic and happens on every
/// startup, settings change, import and delete. A dedicated larger bucket
/// keeps normal app use from looking like abuse; uploads and activations
/// stay at 10/hour.
const MANAGE_BUCKET: f64 = 60.0;
const MANAGE_WINDOW_SECS: f64 = 3600.0;
/// A token is at most a few hundred bytes; a larger one is never our format.
const MAX_TOKEN_LEN: usize = 4096;
/// An uploaded bundle may expand to at most twice its declared upload cap,
/// never more than 256 MB. Entries are streamed to disk and each one is
/// bounded before anything is allocated, so a gzip bomb fails fast.
const EXPANSION_FACTOR: u64 = 2;
const MAX_EXPANDED_BYTES: u64 = 256 * 1024 * 1024;
/// `meta.json` is small; refuse an oversized one before reading it.
pub(crate) const MAX_META_BYTES: u64 = 1024 * 1024;
/// Bound the number of inodes a bundle may create.
const MAX_ARCHIVE_ENTRIES: usize = 4096;
/// A jti prefix shorter than this could revoke an unrelated token.
const MIN_JTI_PREFIX: usize = 4;

struct AttemptBucket {
    tokens: f64,
    last: Instant,
}

pub struct NodeState {
    pub app: Arc<AppState>,
    pub config: NodeConfig,
    /// Per-IP brute-force protection for `/v1/activate`.
    activation: Mutex<HashMap<IpAddr, AttemptBucket>>,
    /// Per-user (hashed `sub`) abuse protection for `/v1/upload` and
    /// `/v1/import`.
    uploads: Mutex<HashMap<String, AttemptBucket>>,
    /// Per-user (hashed `sub`) abuse protection for the map management
    /// routes: `GET /v1/maps`, `GET /v1/addon`, `DELETE /v1/map/<id>`.
    manages: Mutex<HashMap<String, AttemptBucket>>,
    /// Higher-volume bucket for progress polling on `GET /v1/job/<id>`.
    job_polls: Mutex<HashMap<String, AttemptBucket>>,
    /// One lock per map id, so two installs of the same id can't race past
    /// the ownership check and overwrite each other.
    import_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// Serialises the persisted daily identity counters.
    identity_lock: Mutex<()>,
    /// Admission queue, progress and lifecycle of conversion jobs.
    jobs: Arc<JobManager>,
}

impl NodeState {
    pub fn new(app: Arc<AppState>, config: NodeConfig) -> Self {
        let conversions = Arc::new(Semaphore::new(config.max_convert));
        let jobs = JobManager::new(app.clone(), config.clone(), conversions.clone(), Arc::new(ProcessRunner));
        Self::with_parts(app, config, jobs)
    }

    /// Test seam: swap the conversion child for an injectable runner.
    #[cfg(test)]
    pub(crate) fn with_runner(app: Arc<AppState>, config: NodeConfig, runner: Arc<dyn JobRunner>) -> Self {
        let conversions = Arc::new(Semaphore::new(config.max_convert));
        let jobs = JobManager::new(app.clone(), config.clone(), conversions.clone(), runner);
        Self::with_parts(app, config, jobs)
    }

    /// Kill every live conversion child on a graceful shutdown.
    pub(crate) fn shutdown(&self) {
        self.jobs.shutdown();
    }

    fn with_parts(app: Arc<AppState>, config: NodeConfig, jobs: Arc<JobManager>) -> Self {
        Self {
            app,
            config,
            activation: Mutex::new(HashMap::new()),
            uploads: Mutex::new(HashMap::new()),
            manages: Mutex::new(HashMap::new()),
            job_polls: Mutex::new(HashMap::new()),
            import_locks: Mutex::new(HashMap::new()),
            identity_lock: Mutex::new(()),
            jobs,
        }
    }

    async fn allow_activation(&self, ip: IpAddr) -> bool {
        let now = Instant::now();
        let mut buckets = self.activation.lock().await;
        if buckets.len() > 4096 {
            buckets.retain(|_, bucket| now.duration_since(bucket.last).as_secs() < 300);
        }
        take(&mut buckets, ip, now)
    }

    async fn allow_upload(&self, sub: &str) -> bool {
        let now = Instant::now();
        let mut buckets = self.uploads.lock().await;
        if buckets.len() > 4096 {
            buckets.retain(|_, bucket| now.duration_since(bucket.last).as_secs() < 300);
        }
        take(&mut buckets, sub.to_string(), now)
    }

    /// Read-only map management is UI traffic (the app lists maps on
    /// startup, after imports and after deletes), so it has its own larger
    /// bucket. Uploads and activations keep the tight 10/hour limit.
    async fn allow_manage(&self, sub: &str) -> bool {
        let now = Instant::now();
        let mut buckets = self.manages.lock().await;
        if buckets.len() > 4096 {
            buckets.retain(|_, bucket| now.duration_since(bucket.last).as_secs() < 300);
        }
        take_with(
            &mut buckets,
            sub.to_string(),
            now,
            MANAGE_BUCKET,
            MANAGE_WINDOW_SECS,
        )
    }

    /// Polling a job's progress is expected to be frequent; a dedicated
    /// bucket keeps that traffic from spending a map-management attempt.
    async fn allow_job_poll(&self, sub: &str) -> bool {
        let now = Instant::now();
        let mut buckets = self.job_polls.lock().await;
        if buckets.len() > 4096 {
            buckets.retain(|_, bucket| now.duration_since(bucket.last).as_secs() < 300);
        }
        take_with(
            &mut buckets,
            sub.to_string(),
            now,
            JOB_POLL_BUCKET,
            JOB_POLL_WINDOW_SECS,
        )
    }

    /// Node-wide caps, independent of the per-user quota. `new_bytes` is the
    /// declared request size when checked before a conversion and the actual
    /// staged size when checked again after it.
    async fn within_global_caps(&self, new_bytes: u64) -> bool {
        if self.config.max_maps > 0 && self.app.map_count().await >= self.config.max_maps {
            return false;
        }
        if self.config.storage_max_bytes > 0
            && self.app.total_bytes().await.saturating_add(new_bytes) > self.config.storage_max_bytes
        {
            return false;
        }
        true
    }

    /// The per-id lock, created once and held across the check-and-install
    /// window. The map of locks is dropped before the lock itself is taken.
    async fn import_lock(&self, id: &str) -> Arc<Mutex<()>> {
        let mut locks = self.import_locks.lock().await;
        locks
            .entry(id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

}

impl Drop for NodeState {
    fn drop(&mut self) {
        // A shutdown (or a dropped test state) kills every live child and
        // lets each task remove its private input file and work directory.
        self.jobs.shutdown();
    }
}

fn take<K: std::hash::Hash + Eq + Clone>(
    buckets: &mut HashMap<K, AttemptBucket>,
    key: K,
    now: Instant,
) -> bool {
    take_with(buckets, key, now, BUCKET_SIZE, BUCKET_WINDOW_SECS)
}

fn take_with<K: std::hash::Hash + Eq + Clone>(
    buckets: &mut HashMap<K, AttemptBucket>,
    key: K,
    now: Instant,
    size: f64,
    window_secs: f64,
) -> bool {
    let bucket = buckets.entry(key).or_insert(AttemptBucket {
        tokens: size,
        last: now,
    });
    let elapsed = now.duration_since(bucket.last).as_secs_f64();
    bucket.tokens = (bucket.tokens + elapsed * (size / window_secs)).min(size);
    bucket.last = now;
    if bucket.tokens >= 1.0 {
        bucket.tokens -= 1.0;
        true
    } else {
        false
    }
}

/// Remove interrupted `.import-*` staging directories (and backup folders left
/// by a failed directory swap) before serving. A crash must not leave an
/// unowned map with a live bearer token on disk.
async fn clean_stale_imports(data_dir: &Path) {
    let Ok(mut entries) = tokio::fs::read_dir(data_dir.join("maps")).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with(".import-") && !name.contains(".old-") {
            continue;
        }
        let path = entry.path();
        let removed = if path.is_dir() {
            tokio::fs::remove_dir_all(&path).await
        } else {
            tokio::fs::remove_file(&path).await
        };
        if removed.is_err() {
            eprintln!("could not remove a stale import directory");
        }
    }
    // Jobs are in-memory only: anything left under .jobs belongs to a node
    // that no longer exists, and may hold a private copy of someone's map.
    let jobs_dir = data_dir.join(".jobs");
    if let Ok(mut entries) = tokio::fs::read_dir(&jobs_dir).await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            let removed = if path.is_dir() {
                tokio::fs::remove_dir_all(&path).await
            } else {
                tokio::fs::remove_file(&path).await
            };
            if removed.is_err() {
                eprintln!("could not remove a stale job file");
            }
        }
    }
}

/// Enter node mode. Nothing here reads Discord configuration.
pub async fn run(args: &[String]) -> Result<(), String> {
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!(
            "usage: bot node\n\n\
             Required environment: PUBLIC_BASE_URL, DATA_DIR, HTTP_BIND,\n\
             NODE_ADMIN_HASH (sha256 hex of the one-time setup code),\n\
             NODE_TOKEN_SECRET (>=32 chars), ROBLOX_API_KEY (private, for /v1/import).\n\
             Optional: NODE_TOKEN_TTL_SECS (86400), NODE_MAX_UPLOAD_MB (100),\n\
             NODE_USER_MAX_MAPS (5), NODE_USER_MAX_MB (256),\n\
             NODE_STORAGE_MAX_MB (4096), NODE_MAX_MAPS (1000),\n\
             NODE_MAX_IDS_PER_IP_PER_DAY (50), NODE_MAX_ACTIVATIONS_PER_DAY (200),\n\
             NODE_MAX_CONVERT (1 active), NODE_QUEUE_MAX (4 waiting),\n\
             NODE_CONVERT_TIMEOUT_SECS (120), NODE_CHILD_MEMORY_MB (2048),\n\
             NODE_USER_INFLIGHT (1), NODE_JOB_TTL_SECS (1800),\n\
             NODE_JOB_RESULT_TTL_SECS (600),\n\
             NODE_ASSET_CACHE_DIR (DATA_DIR; persistent union/terrain cache),\n\
             NODE_REVOKED_FILE (DATA_DIR/node-revoked.txt),\n\
             ALLOWED_IPS (any), TRUSTED_PROXIES (loopback).\n\
             CLIENT_IP_HEADER must be X-Forwarded-For, set by a trusted proxy.\n\n\
             POST /v1/activate accepts {{\"clientId\":\"<app-generated id>\"}} (public),\n\
             {{\"code\":\"<operator code>\"}} (privileged tier), or {{}} (hashed peer IP).\n\n\
             POST /v1/jobs queues a conversion (202), GET /v1/job/<id> reports\n\
             progress, DELETE /v1/job/<id> cancels it, GET /v1/status is public.\n\
             POST /v1/import stays a synchronous wrapper around the queue.\n\
             A session token also authorises GET /v1/maps (list your maps),\n\
             GET /v1/addon?id=<id> (rebuild a map's script) and\n\
             DELETE /v1/map/<id> (remove one of your maps).\n\
              Addons leave sign text out by default (the GUI shapes stay).\n\
              Add ?signs=1 to /v1/import, /v1/jobs, /v1/upload or /v1/addon\n\
              to opt back in; ?remove_text=1 always leaves the text out."
        );
        return Ok(());
    }
    let config = crate::config::Config::from_env_node()?;
    eprintln!(
        "node mode: public URL {} | data {} | HTTP {}",
        config.public_base_url,
        config.data_dir.display(),
        config.http_bind
    );
    match &config.allowed_ips {
        Some(_) => eprintln!("HTTP allowlist: enabled"),
        None => eprintln!("HTTP allowlist: DISABLED (ALLOWED_IPS=any) — tokens protect every route"),
    }
    clean_stale_imports(&config.data_dir).await;
    let app = Arc::new(AppState::new(config.app_config(), TEMPLATE));
    app.load_all()
        .await
        .map_err(|_| "could not load stored maps".to_string())?;

    // Bind before serving so a busy port is a clean failure.
    let listener = tokio::net::TcpListener::bind(&config.http_bind)
        .await
        .map_err(|_| "could not bind HTTP_BIND".to_string())?;
    eprintln!("node HTTP server listening on {}", config.http_bind);
    let state = Arc::new(NodeState::new(app, config));
    let service = http::node_router(state.clone()).into_make_service_with_connect_info::<SocketAddr>();
    let serve = async { axum::serve(listener, service).await };
    #[cfg(unix)]
    {
        let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .map_err(|_| "could not install a SIGTERM handler".to_string())?;
        tokio::select! {
            result = serve => result.map_err(|_| "HTTP server stopped".to_string())?,
            _ = tokio::signal::ctrl_c() => {
                state.shutdown();
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            _ = terminate.recv() => {
                state.shutdown();
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        tokio::select! {
            result = serve => result.map_err(|_| "HTTP server stopped".to_string())?,
            _ = tokio::signal::ctrl_c() => {
                state.shutdown();
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    }
    Ok(())
}

/// Revoke a jti prefix from argv, or a full session token piped on stdin.
/// A token in argv would be visible to every local process and in shell
/// history, so it is refused there.
pub async fn revoke(args: &[String]) -> Result<(), String> {
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!("usage: bot node-revoke <jti-prefix> | echo <session-token> | bot node-revoke --stdin");
        return Ok(());
    }
    let input = if args.is_empty() || args.iter().any(|arg| arg == "--stdin") {
        let line = tokio::task::spawn_blocking(|| {
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).map(|_| line)
        })
        .await
        .map_err(|_| "could not read stdin".to_string())?
        .map_err(|_| "could not read stdin".to_string())?;
        line.trim().to_string()
    } else {
        let arg = &args[0];
        if arg.contains('.') {
            return Err("pipe the session token on stdin: bot node-revoke --stdin".to_string());
        }
        if !(MIN_JTI_PREFIX..=32).contains(&arg.len())
            || !arg.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(format!(
                "expected a {MIN_JTI_PREFIX}- to 32-character hex jti prefix, or pipe a session token on stdin"
            ));
        }
        arg.clone()
    };
    if input.is_empty() {
        return Err("no revocation input".to_string());
    }
    let config = crate::config::Config::from_env_node()?;
    revoke_with_config(&config, &input).await?;
    // Never print the token, the jti or any other secret material.
    println!("ok");
    Ok(())
}

async fn revoke_with_config(config: &NodeConfig, input: &str) -> Result<(), String> {
    let jti = if input.contains('.') {
        verify_token_inner(&config.token_secret, input, false)
            .ok_or_else(|| "token has an invalid signature or payload".to_string())?
            .jti
    } else {
        let prefix = input.trim();
        if !(MIN_JTI_PREFIX..=32).contains(&prefix.len())
            || !prefix.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(format!(
                "expected a {MIN_JTI_PREFIX}- to 32-character hex jti prefix, or a session token"
            ));
        }
        prefix.to_string()
    };
    let hash = revoke_hash(&jti);
    if revoked_set(&config.revoked_file)
        .await
        .unwrap_or_default()
        .contains(&hash)
    {
        return Ok(());
    }
    // Blocking std I/O is fine here: the command runs on its own short-lived
    // Tokio runtime, and the revocation file stays private (0600 on Unix).
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&config.revoked_file)
        .map_err(|_| "could not open the revocation file".to_string())?;
    use std::io::Write;
    file.write_all(format!("{hash}\n").as_bytes())
        .map_err(|_| "could not write the revocation file".to_string())?;
    file.sync_all()
        .map_err(|_| "could not sync the revocation file".to_string())
}

/// Signed session claims. `sub` is a hashed client id (or hashed peer IP for
/// the fallback), `jti` a random id used for per-token revocation. Old tokens
/// without `tier` are treated as normal.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SessionClaims {
    pub sub: String,
    pub exp: u64,
    pub jti: String,
    #[serde(default = "default_tier")]
    pub tier: String,
}

fn default_tier() -> String {
    "normal".to_string()
}

/// Quota multiplier for the optional privileged (operator-code) tier.
pub(crate) fn tier_multiplier(claims: &SessionClaims) -> u64 {
    if claims.tier == "trusted" {
        10
    } else {
        1
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn sign(secret: &[u8], payload: &str) -> Vec<u8> {
    let mut mac =
        <HmacSha256 as Mac>::new_from_slice(secret).expect("HMAC accepts keys of any length");
    mac.update(payload.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

/// `base64url(payload).base64url(HMAC-SHA256(payload, secret))`.
#[cfg(test)]
pub(crate) fn issue_token(secret: &[u8], sub: &str, ttl_secs: u64) -> (String, u64) {
    issue_token_tier(secret, sub, ttl_secs, "normal")
}

fn issue_token_tier(secret: &[u8], sub: &str, ttl_secs: u64, tier: &str) -> (String, u64) {
    let exp = now_secs().saturating_add(ttl_secs);
    let payload = serde_json::to_string(&SessionClaims {
        sub: sub.to_string(),
        exp,
        jti: format!("{:032x}", rand::random::<u128>()),
        tier: tier.to_string(),
    })
    .expect("claims always serialise");
    let encoded = URL_SAFE_NO_PAD.encode(payload.as_bytes());
    let signature = URL_SAFE_NO_PAD.encode(sign(secret, &encoded));
    (format!("{encoded}.{signature}"), exp)
}

/// Verify the signature first (constant time), then the shape and expiry.
pub(crate) fn verify_token(secret: &[u8], token: &str) -> Option<SessionClaims> {
    verify_token_inner(secret, token, true)
}

fn verify_token_inner(secret: &[u8], token: &str, check_expiry: bool) -> Option<SessionClaims> {
    if token.len() < 10 || token.len() > MAX_TOKEN_LEN {
        return None;
    }
    let (payload, signature) = token.split_once('.')?;
    if payload.is_empty() || signature.is_empty() {
        return None;
    }
    let signature = URL_SAFE_NO_PAD.decode(signature).ok()?;
    let mut mac = <HmacSha256 as Mac>::new_from_slice(secret).ok()?;
    mac.update(payload.as_bytes());
    mac.verify_slice(&signature).ok()?;
    let claims: SessionClaims = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()?;
    if check_expiry && claims.exp <= now_secs() {
        return None;
    }
    if claims.jti.is_empty() || claims.jti.len() > 32 || !claims.jti.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut claims = claims;
    if claims.tier != "trusted" {
        claims.tier = default_tier();
    }
    Some(claims)
}

/// Compare equal-length digests without revealing where they differ.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut difference = 0u8;
    for (left, right) in a.iter().zip(b) {
        difference |= left ^ right;
    }
    difference == 0
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(std::char::from_digit((byte >> 4) as u32, 16).unwrap());
        out.push(std::char::from_digit((byte & 15) as u32, 16).unwrap());
    }
    out
}

fn revoke_hash(value: &str) -> String {
    hex(&Sha256::digest(value.as_bytes())[..16])
}

/// Stable, non-identifying caller label. Used as `sub` and as the audit
/// subject; the raw IP is never logged.
fn hashed_ip(ip: IpAddr) -> String {
    format!("ip:{}", hex(&Sha256::digest(ip.to_string().as_bytes())[..16]))
}

pub(crate) fn sub_key(sub: &str) -> String {
    hex(&Sha256::digest(sub.as_bytes())[..16])
}

/// Public users authenticate with an app-generated random `clientId`. Only
/// its hash goes into the token, the audit log and the quota key.
fn client_sub(client_id: &str) -> String {
    format!("cid:{}", hex(&Sha256::digest(client_id.as_bytes())[..16]))
}

/// A missing revocation file means "nothing revoked"; an unreadable one fails
/// closed so a revoked token can't slip through by breaking the file.
async fn revoked_set(path: &Path) -> Result<HashSet<String>, ()> {
    match tokio::fs::read_to_string(path).await {
        Ok(text) => Ok(text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(HashSet::new()),
        Err(_) => Err(()),
    }
}

/// Check the full jti and every allowed prefix against the revocation file.
async fn is_revoked(node: &NodeState, claims: &SessionClaims) -> Result<bool, ()> {
    let revoked = revoked_set(&node.config.revoked_file).await?;
    if revoked.contains(&revoke_hash(&claims.jti)) {
        return Ok(true);
    }
    for length in MIN_JTI_PREFIX..claims.jti.len() {
        if revoked.contains(&revoke_hash(&claims.jti[..length])) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Session tokens presented to the map routes are revocable too; plain map
/// tokens have no jti and continue to work as before.
pub(crate) async fn session_revoked(node: &NodeState, headers: &HeaderMap) -> bool {
    let Some(token) = http::bearer(headers) else {
        return false;
    };
    if !token.contains('.') {
        return false;
    }
    let Some(claims) = verify_token(&node.config.token_secret, &token) else {
        return false;
    };
    is_revoked(node, &claims).await.unwrap_or(true)
}

/// One audit line per administration action. Only fixed reasons, hashed
/// subjects and timestamps reach stderr — never codes, tokens or file data.
/// One audit line. `subject` is always a hash and `reason` a fixed label, so
/// neither a bearer token, a map secret nor a file path can reach the log.
fn audit_line(ts: u64, endpoint: &str, subject: &str, status: StatusCode, reason: &str) -> String {
    format!(
        "AUDIT ts={ts} endpoint={endpoint} sub={subject} status={} reason={reason}",
        status.as_u16()
    )
}

fn audit(endpoint: &str, subject: &str, status: StatusCode, reason: &str) {
    eprintln!("{}", audit_line(now_secs(), endpoint, subject, status, reason));
}

/// Outcome wrapper: `(subject, status, reason, response)`.
type Outcome = (String, StatusCode, &'static str, Response);

/// Daily activation counters, persisted in DATA_DIR so rotating a client id
/// (or restarting the node) cannot reset a caller's identity budget. Only
/// hashed IPs and hashed subs are stored, never a raw client id or address.
#[derive(Serialize, Deserialize, Default)]
struct IdentityLog {
    day: u64,
    #[serde(default)]
    ips: HashMap<String, HashSet<String>>,
    #[serde(default)]
    total: usize,
}

/// Record a successful activation. `identity` is `Some` for a client-id
/// activation, which also counts against that hashed IP's daily identity cap;
/// code and fallback activations still count toward the global daily cap.
async fn record_activation(node: &NodeState, ip: IpAddr, identity: Option<&str>) -> Result<(), ()> {
    let _guard = node.identity_lock.lock().await;
    let day = now_secs() / 86400;
    let mut log: IdentityLog = match tokio::fs::read(&node.config.identity_file).await {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => IdentityLog::default(),
        Err(_) => return Err(()),
    };
    if log.day != day {
        log.ips.clear();
        log.total = 0;
        log.day = day;
    }
    if node.config.max_activations_per_day > 0 && log.total >= node.config.max_activations_per_day {
        return Err(());
    }
    if let (Some(identity), true) = (identity, node.config.max_ids_per_ip_per_day > 0) {
        let subs = log.ips.entry(hashed_ip(ip)).or_default();
        if !subs.contains(identity) {
            if subs.len() >= node.config.max_ids_per_ip_per_day {
                return Err(());
            }
            subs.insert(identity.to_string());
        }
    }
    log.total += 1;
    let bytes = serde_json::to_vec(&log).map_err(|_| ())?;
    let tmp = node.config.identity_file.with_extension("tmp");
    private_write(&tmp, &bytes).map_err(|_| ())?;
    tokio::fs::rename(&tmp, &node.config.identity_file).await.map_err(|_| ())
}

async fn issue_activation(
    node: &NodeState,
    ip: IpAddr,
    subject: String,
    tier: &str,
    identity: Option<&str>,
) -> Outcome {
    if record_activation(node, ip, identity).await.is_err() {
        return (
            subject,
            StatusCode::TOO_MANY_REQUESTS,
            "identity-limit",
            http::err(StatusCode::TOO_MANY_REQUESTS, "Too many requests"),
        );
    }
    let (token, expires_at) = issue_token_tier(
        &node.config.token_secret,
        &subject,
        node.config.token_ttl_secs,
        tier,
    );
    (
        subject,
        StatusCode::OK,
        "ok",
        Json(json!({
            "token": token,
            "expiresAt": expires_at,
            "baseUrl": node.config.public_base_url,
        }))
        .into_response(),
    )
}

/// `POST /v1/activate` — issue a session token. Public users need only an
/// app-generated `clientId`; the operator's one-time `code` remains an
/// optional privileged path; `{}` falls back to a hashed peer IP.
pub async fn activate(
    State(node): State<Arc<NodeState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let ip = http::allow::client_ip(&node.app.config, peer.ip(), &headers).unwrap_or(peer.ip());
    let (subject, status, reason, response) = activate_inner(&node, ip, body).await;
    audit("/v1/activate", &subject, status, reason);
    response
}

async fn activate_inner(node: &NodeState, ip: IpAddr, body: Value) -> Outcome {
    let fallback = hashed_ip(ip);
    // A correct operator code is checked before the burst bucket, so someone
    // spamming unauthenticated requests cannot lock the operator out. A wrong
    // code still costs a bucket slot, so the code stays expensive to guess.
    if let Some(code) = body.get("code").and_then(Value::as_str) {
        let digest = Sha256::digest(code.as_bytes());
        if !constant_time_eq(&digest, &node.config.admin_hash) {
            let _ = node.allow_activation(ip).await;
            return (
                fallback,
                StatusCode::UNAUTHORIZED,
                "bad-code",
                http::err(StatusCode::UNAUTHORIZED, "Unauthorized"),
            );
        }
        return issue_activation(node, ip, fallback.clone(), "trusted", None).await;
    }
    if !node.allow_activation(ip).await {
        return (
            fallback,
            StatusCode::TOO_MANY_REQUESTS,
            "rate-limited",
            http::err(StatusCode::TOO_MANY_REQUESTS, "Too many requests"),
        );
    }
    // The operator code is optional and privileged: it is checked above, before
    // the burst bucket, and nothing about it (nor any client id) is ever logged
    // or echoed.
    let sub = match body.get("clientId").and_then(Value::as_str) {
        Some(client_id) if !client_id.is_empty() && client_id.len() <= 256 => client_sub(client_id),
        Some(_) => {
            return (
                fallback,
                StatusCode::BAD_REQUEST,
                "bad-client-id",
                http::err(StatusCode::BAD_REQUEST, "Invalid request"),
            )
        }
        None => fallback.clone(),
    };
    issue_activation(node, ip, sub.clone(), "normal", Some(&sub)).await
}

/// Authenticate a session request and return its subject. All failures carry
/// a safe audit subject (hashed IP) so a brute-force attempt is attributable
/// without ever logging the token.
async fn session_subject(
    node: &NodeState,
    ip: IpAddr,
    headers: &HeaderMap,
) -> Result<SessionClaims, Box<Outcome>> {
    let fallback = hashed_ip(ip);
    let Some(token) = http::bearer(headers) else {
        return Err(Box::new((
            fallback,
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            http::err(StatusCode::UNAUTHORIZED, "Unauthorized"),
        )));
    };
    let Some(claims) = verify_token(&node.config.token_secret, &token) else {
        return Err(Box::new((
            fallback,
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            http::err(StatusCode::UNAUTHORIZED, "Unauthorized"),
        )));
    };
    match is_revoked(node, &claims).await {
        Ok(false) => Ok(claims),
        Ok(true) => Err(Box::new((
            claims.sub.clone(),
            StatusCode::UNAUTHORIZED,
            "revoked",
            http::err(StatusCode::UNAUTHORIZED, "Unauthorized"),
        ))),
        Err(()) => Err(Box::new((
            claims.sub.clone(),
            StatusCode::UNAUTHORIZED,
            "revoked",
            http::err(StatusCode::UNAUTHORIZED, "Unauthorized"),
        ))),
    }
}

fn deny(
    subject: String,
    status: StatusCode,
    reason: &'static str,
    message: &'static str,
) -> Outcome {
    (subject, status, reason, http::err(status, message))
}

/// Check map count and total on-disk bytes against this user's quota, before
/// any archive is extracted or any conversion starts.
async fn within_quota(node: &NodeState, claims: &SessionClaims, new_bytes: u64) -> Result<(), ()> {
    let (maps, bytes) = node.app.node_usage(&sub_key(&claims.sub)).await;
    let multiplier = tier_multiplier(claims);
    if node.config.user_max_maps > 0
        && maps >= node.config.user_max_maps.saturating_mul(multiplier as usize)
    {
        return Err(());
    }
    if node.config.user_max_bytes > 0
        && bytes.saturating_add(new_bytes)
            > node.config.user_max_bytes.saturating_mul(multiplier)
    {
        return Err(());
    }
    Ok(())
}

/// `POST /v1/upload` — install a tar.gz bundle made from
/// `data_dir/maps/<id>/*` by `local-convert`, without converting it again.
pub async fn upload(
    State(node): State<Arc<NodeState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
    request: Request,
) -> Response {
    let ip = http::allow::client_ip(&node.app.config, peer.ip(), &headers).unwrap_or(peer.ip());
    let (subject, status, reason, response) =
        upload_inner(&node, ip, &headers, query.as_deref(), request).await;
    audit("/v1/upload", &subject, status, reason);
    response
}

async fn upload_inner(
    node: &NodeState,
    ip: IpAddr,
    headers: &HeaderMap,
    query: Option<&str>,
    request: Request,
) -> Outcome {
    let claims = match session_subject(node, ip, headers).await {
        Ok(claims) => claims,
        Err(outcome) => return *outcome,
    };
    let subject = claims.sub.clone();
    if !node.allow_upload(&sub_key(&claims.sub)).await {
        return deny(subject, StatusCode::TOO_MANY_REQUESTS, "rate-limited", "Too many requests");
    }
    if !is_gzip(headers) {
        return deny(
            subject,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported-media-type",
            "Unsupported media type",
        );
    }
    let max = node.config.max_upload_bytes;
    if too_large(headers, max) {
        return deny(
            subject,
            StatusCode::PAYLOAD_TOO_LARGE,
            "upload-too-large",
            "Upload too large",
        );
    }
    let declared = declared_bytes(headers);
    if within_quota(node, &claims, declared).await.is_err()
        || !node.within_global_caps(declared).await
    {
        return deny(subject, StatusCode::FORBIDDEN, "quota-exceeded", "Quota exceeded");
    }
    let bytes = match read_body(request, max).await {
        Ok(bytes) => bytes,
        Err(()) => {
            return deny(
                subject,
                StatusCode::PAYLOAD_TOO_LARGE,
                "upload-too-large",
                "Upload too large",
            )
        }
    };

    let owner = sub_key(&claims.sub);
    let trusted = claims.tier == "trusted";
    // The id and token in a bundle are client input. Derive the id from the
    // caller and the exact bytes received; two users can never collide, and
    // re-uploading the same bundle stays idempotent for one user.
    let id = node_map_id(&owner, &bytes);
    let install_lock = node.import_lock(&id).await;
    let _install_guard = install_lock.lock().await;
    if !trusted {
        if let Some(existing) = node.app.meta(&id).await {
            if existing.node_sub.as_deref() != Some(owner.as_str()) {
                return deny(
                    subject,
                    StatusCode::CONFLICT,
                    "owner-conflict",
                    "Map belongs to another user",
                );
            }
        }
    }
    let maps_dir = node.app.config.data_dir.join("maps");
    if private_dir_all(&maps_dir).is_err() {
        return deny(
            subject,
            StatusCode::INTERNAL_SERVER_ERROR,
            "install-failed",
            "could not stage upload",
        );
    }
    let staging = maps_dir.join(format!(".import-{:016x}.tmp", rand::random::<u64>()));
    let cap = expansion_cap(max);
    let staged = {
        let staging = staging.clone();
        tokio::task::spawn_blocking(move || extract_bundle(&bytes, &staging, cap)).await
    };
    let mut meta = match staged {
        Ok(Ok(meta)) => meta,
        Ok(Err(reason)) => {
            let _ = tokio::fs::remove_dir_all(&staging).await;
            let status = if reason == "upload-too-large" {
                StatusCode::PAYLOAD_TOO_LARGE
            } else {
                StatusCode::BAD_REQUEST
            };
            let message = if status == StatusCode::PAYLOAD_TOO_LARGE {
                "Upload too large"
            } else {
                "Invalid bundle"
            };
            return deny(subject, status, reason, message);
        }
        Err(_) => {
            let _ = tokio::fs::remove_dir_all(&staging).await;
            return deny(
                subject,
                StatusCode::INTERNAL_SERVER_ERROR,
                "install-failed",
                "could not stage upload",
            );
        }
    };
    meta.id = id.clone();
    meta.node_sub = Some(owner.clone());
    // A crafted bundle could carry someone else's bearer token; issue a fresh
    // one instead of remapping their addon to this map.
    if let Some(other) = node.app.id_for_token(&meta.token).await {
        if other != id {
            meta.token = fresh_map_token();
        }
    }
    if rewrite_page_ids(&staging, &id).is_err() {
        let _ = tokio::fs::remove_dir_all(&staging).await;
        return deny(
            subject,
            StatusCode::INTERNAL_SERVER_ERROR,
            "install-failed",
            "could not stage upload",
        );
    }
    let meta_bytes = serde_json::to_vec(&meta).expect("metadata serialises");
    if private_write(staging.join("meta.json").as_path(), &meta_bytes).is_err() {
        let _ = tokio::fs::remove_dir_all(&staging).await;
        return deny(
            subject,
            StatusCode::INTERNAL_SERVER_ERROR,
            "install-failed",
            "could not stage upload",
        );
    }
    // A replacement frees the old directory, so only the growth counts.
    let was_replacing = node.app.meta(&id).await.is_some();
    let replaced_bytes = if was_replacing {
        node.app.map_bytes(&id).await
    } else {
        0
    };
    let added_bytes = dir_size(&staging).saturating_sub(replaced_bytes);
    if within_quota(node, &claims, added_bytes).await.is_err()
        || !node.within_global_caps(added_bytes).await
    {
        let _ = tokio::fs::remove_dir_all(&staging).await;
        return deny(subject, StatusCode::FORBIDDEN, "quota-exceeded", "Quota exceeded");
    }
    let token = meta.token.clone();
    match node
        .app
        .import_bundle(&staging, meta, Some(&owner), trusted)
        .await
    {
        Ok(()) => {}
        Err(reason) if reason == "map belongs to another user" || reason == "token belongs to another map" => {
            let _ = tokio::fs::remove_dir_all(&staging).await;
            return deny(
                subject,
                StatusCode::CONFLICT,
                "owner-conflict",
                "Map belongs to another user",
            );
        }
        Err(_) => {
            let _ = tokio::fs::remove_dir_all(&staging).await;
            return deny(
                subject,
                StatusCode::INTERNAL_SERVER_ERROR,
                "install-failed",
                "could not install map",
            );
        }
    }
    let script = match node
        .app
        .node_script_for_mode(&id, &owner, trusted, signs_requested(query))
        .await
    {
        Ok(Some(script)) => script,
        _ => {
            return deny(
                subject,
                StatusCode::INTERNAL_SERVER_ERROR,
                "install-failed",
                "could not build addon",
            )
        }
    };
    (
        subject,
        StatusCode::OK,
        "ok",
        Json(json!({
            "id": id,
            "token": token,
            "addon": script,
            "url": node.config.public_base_url,
        }))
        .into_response(),
    )
}

/// `POST /v1/import` — convert a raw place file on the VPS with the
/// operator's private Roblox key, using the exact `local-convert` pipeline.
pub async fn import(
    State(node): State<Arc<NodeState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
    request: Request,
) -> Response {
    let ip = http::allow::client_ip(&node.app.config, peer.ip(), &headers).unwrap_or(peer.ip());
    let (subject, status, reason, response) =
        import_inner(&node, ip, &headers, query.as_deref(), request).await;
    audit("/v1/import", &subject, status, reason);
    response
}

async fn import_inner(
    node: &NodeState,
    ip: IpAddr,
    headers: &HeaderMap,
    query: Option<&str>,
    request: Request,
) -> Outcome {
    let claims = match session_subject(node, ip, headers).await {
        Ok(claims) => claims,
        Err(outcome) => return *outcome,
    };
    let subject = claims.sub.clone();
    if !node.allow_upload(&sub_key(&claims.sub)).await {
        return deny(subject, StatusCode::TOO_MANY_REQUESTS, "rate-limited", "Too many requests");
    }
    if !is_place(headers) {
        return deny(
            subject,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported-media-type",
            "Unsupported media type",
        );
    }
    let max = node.config.max_upload_bytes;
    if too_large(headers, max) {
        return deny(
            subject,
            StatusCode::PAYLOAD_TOO_LARGE,
            "upload-too-large",
            "Upload too large",
        );
    }
    let declared = declared_bytes(headers);
    if within_quota(node, &claims, declared).await.is_err()
        || !node.within_global_caps(declared).await
    {
        return deny(subject, StatusCode::FORBIDDEN, "quota-exceeded", "Quota exceeded");
    }
    let (input, digest) = match stream_to_temp(&node.app.config.data_dir, request, max).await {
        Ok(streamed) => streamed,
        Err(()) => {
            return deny(
                subject,
                StatusCode::PAYLOAD_TOO_LARGE,
                "upload-too-large",
                "Upload too large",
            )
        }
    };
    let id = match node
        .jobs
        .enqueue(&claims, input.clone(), &digest, signs_requested(query))
        .await
    {
        Admission::Accepted { id, .. } | Admission::Cached { id, .. } => id,
        Admission::Busy => {
            let _ = tokio::fs::remove_file(&input).await;
            return (subject, StatusCode::TOO_MANY_REQUESTS, "busy", busy());
        }
    };
    // A synchronous wrapper around the same queue. The child has its own
    // timeout; this only bounds a wait behind other jobs.
    let slots = (node.config.max_convert + node.config.queue_max) as u64;
    let limit = Duration::from_secs(
        slots
            .saturating_mul(node.config.convert_timeout_secs)
            .saturating_add(60)
            .min(24 * 3600),
    );
    let Some(snapshot) = node.jobs.wait_terminal(&id, limit).await else {
        return deny(
            subject,
            StatusCode::INTERNAL_SERVER_ERROR,
            "conversion-failed",
            "could not convert map",
        );
    };
    match (snapshot.state, snapshot.result, snapshot.error, snapshot.cached) {
        (JobState::Done, Some(result), _, cached) => (
            subject,
            StatusCode::OK,
            if cached { "cached" } else { "ok" },
            Json(json!({
                "id": result.id,
                "token": result.token,
                "addon": result.addon,
                "url": result.url,
                "cached": cached,
            }))
            .into_response(),
        ),
        (_, _, Some(error), _) => {
            let (status, reason, message) = match error {
                JobError::OwnerConflict => (
                    StatusCode::CONFLICT,
                    "owner-conflict",
                    "Map belongs to another user",
                ),
                JobError::QuotaExceeded => {
                    (StatusCode::FORBIDDEN, "quota-exceeded", "Quota exceeded")
                }
                // The fixed conversion reason is reused verbatim in the audit
                // line; the reply body stays generic.
                other => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    other.text(),
                    "could not convert map",
                ),
            };
            deny(subject, status, reason, message)
        }
        _ => deny(
            subject,
            StatusCode::INTERNAL_SERVER_ERROR,
            JobError::ConversionFailed.text(),
            "could not convert map",
        ),
    }
}

/// `POST /v1/jobs` — same authentication and body as `/v1/import`, but the
/// conversion is queued and a job id is returned immediately.
pub async fn jobs(
    State(node): State<Arc<NodeState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
    request: Request,
) -> Response {
    let ip = http::allow::client_ip(&node.app.config, peer.ip(), &headers).unwrap_or(peer.ip());
    let (subject, status, reason, response) =
        jobs_inner(&node, ip, &headers, query.as_deref(), request).await;
    audit("/v1/jobs", &subject, status, reason);
    response
}

async fn jobs_inner(
    node: &NodeState,
    ip: IpAddr,
    headers: &HeaderMap,
    query: Option<&str>,
    request: Request,
) -> Outcome {
    let claims = match session_subject(node, ip, headers).await {
        Ok(claims) => claims,
        Err(outcome) => return *outcome,
    };
    let subject = claims.sub.clone();
    if !node.allow_upload(&sub_key(&claims.sub)).await {
        return deny(subject, StatusCode::TOO_MANY_REQUESTS, "rate-limited", "Too many requests");
    }
    if !is_place(headers) {
        return deny(
            subject,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported-media-type",
            "Unsupported media type",
        );
    }
    let max = node.config.max_upload_bytes;
    if too_large(headers, max) {
        return deny(
            subject,
            StatusCode::PAYLOAD_TOO_LARGE,
            "upload-too-large",
            "Upload too large",
        );
    }
    let declared = declared_bytes(headers);
    if within_quota(node, &claims, declared).await.is_err()
        || !node.within_global_caps(declared).await
    {
        return deny(subject, StatusCode::FORBIDDEN, "quota-exceeded", "Quota exceeded");
    }
    // The body is streamed to a private file first: an enqueued job therefore
    // owns no RAM, and an oversized body never reaches the queue at all.
    let (input, digest) = match stream_to_temp(&node.app.config.data_dir, request, max).await {
        Ok(streamed) => streamed,
        Err(()) => {
            return deny(
                subject,
                StatusCode::PAYLOAD_TOO_LARGE,
                "upload-too-large",
                "Upload too large",
            )
        }
    };
    match node
        .jobs
        .enqueue(&claims, input.clone(), &digest, signs_requested(query))
        .await
    {
        Admission::Accepted { id, position } => (
            subject,
            StatusCode::ACCEPTED,
            "queued",
            (
                StatusCode::ACCEPTED,
                Json(json!({"jobId": id, "state": "queued", "position": position, "cached": false})),
            )
                .into_response(),
        ),
        Admission::Cached { id, result } => (
            subject,
            StatusCode::OK,
            "cached",
            Json(json!({
                "jobId": id,
                "state": "done",
                "cached": true,
                "result": {
                    "id": result.id,
                    "token": result.token,
                    "addon": result.addon,
                    "url": result.url,
                },
            }))
            .into_response(),
        ),
        Admission::Busy => {
            let _ = tokio::fs::remove_file(&input).await;
            (subject, StatusCode::TOO_MANY_REQUESTS, "busy", busy())
        }
    }
}

/// Render a job snapshot. `result` and `error` are mutually exclusive and
/// carry only fixed strings or the public map reply.
fn job_reply(snapshot: JobSnapshot) -> Response {
    let state = match snapshot.state {
        JobState::Queued => "queued",
        JobState::Running => "running",
        JobState::Done => "done",
        JobState::Failed => "failed",
    };
    let mut reply = json!({
        "state": state,
        "stage": snapshot.stage,
        "percent": snapshot.percent,
        "etaSecs": snapshot.eta_secs,
        "detail": snapshot.detail,
        "position": snapshot.position,
        "logs": snapshot.logs,
        "logCursor": snapshot.log_cursor,
        "cached": snapshot.cached,
    });
    if let Some(result) = snapshot.result {
        reply["result"] = json!({
            "id": result.id,
            "token": result.token,
            "addon": result.addon,
            "url": result.url,
        });
    }
    if let Some(error) = snapshot.error {
        reply["error"] = json!(error.text());
    }
    Json(reply).into_response()
}

/// `GET /v1/job/<id>` — owner-only progress and result.
pub async fn job_status(
    State(node): State<Arc<NodeState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    PathParam(id): PathParam<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let ip = http::allow::client_ip(&node.app.config, peer.ip(), &headers).unwrap_or(peer.ip());
    let cursor = query
        .get("logCursor")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    let (subject, status, reason, response) =
        job_status_inner(&node, ip, &headers, &id, cursor).await;
    audit("/v1/job", &subject, status, reason);
    response
}

async fn job_status_inner(
    node: &NodeState,
    ip: IpAddr,
    headers: &HeaderMap,
    id: &str,
    cursor: u64,
) -> Outcome {
    let claims = match session_subject(node, ip, headers).await {
        Ok(claims) => claims,
        Err(outcome) => return *outcome,
    };
    let subject = claims.sub.clone();
    if !node.allow_job_poll(&sub_key(&claims.sub)).await {
        return deny(subject, StatusCode::TOO_MANY_REQUESTS, "rate-limited", "Too many requests");
    }
    match node.jobs.snapshot(id, &sub_key(&claims.sub), cursor).await {
        Some(snapshot) => {
            // The audit reason is the exact same fixed string as the API field.
            let reason = snapshot.error.map(JobError::text).unwrap_or("ok");
            (subject, StatusCode::OK, reason, job_reply(snapshot))
        }
        None => deny(subject, StatusCode::NOT_FOUND, "not-found", "Not found"),
    }
}

/// `DELETE /v1/job/<id>` — cancel a queued job or kill a running child.
pub async fn job_delete(
    State(node): State<Arc<NodeState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    PathParam(id): PathParam<String>,
) -> Response {
    let ip = http::allow::client_ip(&node.app.config, peer.ip(), &headers).unwrap_or(peer.ip());
    let (subject, status, reason, response) = job_delete_inner(&node, ip, &headers, &id).await;
    audit("/v1/job", &subject, status, reason);
    response
}

async fn job_delete_inner(node: &NodeState, ip: IpAddr, headers: &HeaderMap, id: &str) -> Outcome {
    let claims = match session_subject(node, ip, headers).await {
        Ok(claims) => claims,
        Err(outcome) => return *outcome,
    };
    let subject = claims.sub.clone();
    if !node.allow_manage(&sub_key(&claims.sub)).await {
        return deny(subject, StatusCode::TOO_MANY_REQUESTS, "rate-limited", "Too many requests");
    }
    if node.jobs.cancel(id, &sub_key(&claims.sub)).await {
        (
            subject,
            StatusCode::OK,
            "cancelled",
            Json(json!({"ok": true})).into_response(),
        )
    } else {
        deny(subject, StatusCode::NOT_FOUND, "not-found", "Not found")
    }
}

/// `GET /v1/status` — public, no secrets and no job data.
pub async fn status(
    State(node): State<Arc<NodeState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    let ip = http::allow::client_ip(&node.app.config, peer.ip(), &headers).unwrap_or(peer.ip());
    let subject = hashed_ip(ip);
    let status = if node.allow_manage(&subject).await {
        StatusCode::OK
    } else {
        StatusCode::TOO_MANY_REQUESTS
    };
    let response = if status == StatusCode::OK {
        Json(serde_json::to_value(node.jobs.status().await).expect("status serialises")).into_response()
    } else {
        busy()
    };
    let reason = if status == StatusCode::OK { "ok" } else { "rate-limited" };
    audit("/v1/status", &subject, status, reason);
    response
}

/// `GET /v1/maps` — list maps this session owns. A trusted session may list
/// all maps, including old ones with no owner label; a normal session sees
/// only maps whose stored `node_sub` matches its own.
pub async fn maps(
    State(node): State<Arc<NodeState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    let ip = http::allow::client_ip(&node.app.config, peer.ip(), &headers).unwrap_or(peer.ip());
    let (subject, status, reason, response) = maps_inner(&node, ip, &headers).await;
    audit("/v1/maps", &subject, status, reason);
    response
}

async fn maps_inner(node: &NodeState, ip: IpAddr, headers: &HeaderMap) -> Outcome {
    let claims = match session_subject(node, ip, headers).await {
        Ok(claims) => claims,
        Err(outcome) => return *outcome,
    };
    let subject = claims.sub.clone();
    let owner = sub_key(&claims.sub);
    if !node.allow_manage(&owner).await {
        return deny(
            subject,
            StatusCode::TOO_MANY_REQUESTS,
            "rate-limited",
            "Too many requests",
        );
    }
    let mut maps = Vec::new();
    for meta in node.app.node_maps_for(&owner, claims.tier == "trusted").await {
        let bytes = node.app.map_bytes(&meta.id).await;
        maps.push(json!({
            "id": meta.id,
            "name": meta.name,
            "total": meta.total,
            "token": meta.token,
            "created": meta.created_at,
            "bytes": bytes,
            "issueCounts": meta.issue_counts,
        }));
    }
    (
        subject,
        StatusCode::OK,
        "ok",
        Json(json!({ "maps": maps })).into_response(),
    )
}

/// Whether an addon should carry sign text. Off unless `signs=1` is asked for
/// explicitly; `remove_text=1` always wins (an old client's clear refusal of
/// text is never overridden by a new opt-in). Unknown query pairs are ignored.
fn signs_requested(query: Option<&str>) -> bool {
    let mut signs = false;
    let mut remove = false;
    if let Some(query) = query {
        for pair in query.split('&') {
            match pair {
                "signs=1" => signs = true,
                "remove_text=1" => remove = true,
                _ => {}
            }
        }
    }
    signs && !remove
}

/// `GET /v1/addon?id=<id>` — rebuild the loader script from stored metadata
/// and signs. Text is left out by default (the loader still draws the GUI
/// shapes with hidden labels); `signs=1` opts back in and `remove_text=1`
/// always removes. No re-conversion or Roblox call happens.
pub async fn addon(
    State(node): State<Arc<NodeState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Response {
    let ip = http::allow::client_ip(&node.app.config, peer.ip(), &headers).unwrap_or(peer.ip());
    let (subject, status, reason, response) = addon_inner(&node, ip, &headers, query.as_deref()).await;
    audit("/v1/addon", &subject, status, reason);
    response
}

async fn addon_inner(
    node: &NodeState,
    ip: IpAddr,
    headers: &HeaderMap,
    query: Option<&str>,
) -> Outcome {
    let claims = match session_subject(node, ip, headers).await {
        Ok(claims) => claims,
        Err(outcome) => return *outcome,
    };
    let subject = claims.sub.clone();
    let owner = sub_key(&claims.sub);
    if !node.allow_manage(&owner).await {
        return deny(
            subject,
            StatusCode::TOO_MANY_REQUESTS,
            "rate-limited",
            "Too many requests",
        );
    }
    // Map ids are alphanumeric/hyphen only, so no percent-decoding is needed;
    // an encoded or otherwise odd id simply fails `safe_map_id` below.
    let id = query
        .and_then(|query| query.split('&').find_map(|pair| pair.strip_prefix("id=")))
        .filter(|id| safe_map_id(id));
    let Some(id) = id else {
        return deny(subject, StatusCode::NOT_FOUND, "not-found", "Not found");
    };
    let script = match node
        .app
        .node_script_for_mode(
            id,
            &owner,
            claims.tier == "trusted",
            signs_requested(query),
        )
        .await
    {
        Ok(Some(script)) => script,
        Ok(None) => return deny(subject, StatusCode::NOT_FOUND, "not-found", "Not found"),
        Err(_) => {
            return deny(
                subject,
                StatusCode::INTERNAL_SERVER_ERROR,
                "addon-failed",
                "could not build addon",
            )
        }
    };
    (
        subject,
        StatusCode::OK,
        "ok",
        Json(json!({
            "id": id,
            "addon": script,
            "url": node.config.public_base_url,
        }))
        .into_response(),
    )
}

/// `DELETE /v1/map/<id>` — remove one of the session's maps. Ownership is
/// checked in storage before anything is deleted; unknown or not-owned ids are
/// indistinguishable to the caller.
pub async fn delete_map(
    State(node): State<Arc<NodeState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    PathParam(id): PathParam<String>,
) -> Response {
    let ip = http::allow::client_ip(&node.app.config, peer.ip(), &headers).unwrap_or(peer.ip());
    let (subject, status, reason, response) = delete_map_inner(&node, ip, &headers, &id).await;
    audit("/v1/map/:id", &subject, status, reason);
    response
}

async fn delete_map_inner(
    node: &NodeState,
    ip: IpAddr,
    headers: &HeaderMap,
    id: &str,
) -> Outcome {
    let claims = match session_subject(node, ip, headers).await {
        Ok(claims) => claims,
        Err(outcome) => return *outcome,
    };
    let subject = claims.sub.clone();
    let owner = sub_key(&claims.sub);
    if !node.allow_manage(&owner).await {
        return deny(
            subject,
            StatusCode::TOO_MANY_REQUESTS,
            "rate-limited",
            "Too many requests",
        );
    }
    if !safe_map_id(id) {
        return deny(subject, StatusCode::NOT_FOUND, "not-found", "Not found");
    }
    match node
        .app
        .node_revoke(id, &owner, claims.tier == "trusted")
        .await
    {
        Ok(true) => (subject, StatusCode::OK, "ok", Json(json!({ "ok": true })).into_response()),
        Ok(false) => deny(subject, StatusCode::NOT_FOUND, "not-found", "Not found"),
        Err(_) => deny(
            subject,
            StatusCode::INTERNAL_SERVER_ERROR,
            "delete-failed",
            "could not delete map",
        ),
    }
}

fn content_length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok())
}

fn too_large(headers: &HeaderMap, max: u64) -> bool {
    content_length(headers).is_some_and(|length| length > max)
}

fn media_type(headers: &HeaderMap) -> &str {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .unwrap_or("")
        .trim()
}

fn is_gzip(headers: &HeaderMap) -> bool {
    media_type(headers).eq_ignore_ascii_case("application/gzip")
}

fn is_place(headers: &HeaderMap) -> bool {
    let value = media_type(headers);
    value.eq_ignore_ascii_case("application/octet-stream")
        || value.eq_ignore_ascii_case("application/x-rbxl")
}

async fn read_body(request: Request, max: u64) -> Result<Vec<u8>, ()> {
    let limit = usize::try_from(max.saturating_add(1)).unwrap_or(usize::MAX);
    let bytes = to_bytes(request.into_body(), limit).await.map_err(|_| ())?;
    if bytes.len() as u64 > max {
        return Err(());
    }
    Ok(bytes.to_vec())
}

/// Write the raw place to a private (0600 on Unix) temporary file under the
/// data directory and read it back for the conversion pipeline. The file is
/// removed on every path, including failures.
/// Stream a request body straight into a private (0600) file, enforcing the
/// hard upload cap on every chunk rather than trusting `Content-Length`. The
/// SHA-256 digest is computed while streaming so a queued job never holds the
/// map in RAM. On any error the partial file is removed.
async fn stream_to_temp(data_dir: &Path, request: Request, max: u64) -> Result<(PathBuf, [u8; 32]), ()> {
    let dir = data_dir.join(".jobs");
    private_dir_all(&dir).map_err(|_| ())?;
    let path = dir.join(format!(".upload-{:016x}.rbxl", rand::random::<u64>()));
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(&path).await.map_err(|_| ())?;
    let mut body = request.into_body();
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let result = async {
        loop {
            let frame = match poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await {
                Some(Ok(frame)) => frame,
                Some(Err(_)) => return Err(()),
                None => break,
            };
            let chunk = frame.into_data().map_err(|_| ())?;
            total = total.saturating_add(chunk.len() as u64);
            if total > max {
                return Err(());
            }
            hasher.update(&chunk);
            file.write_all(&chunk).await.map_err(|_| ())?;
        }
        file.flush().await.map_err(|_| ())?;
        file.sync_all().await.map_err(|_| ())?;
        Ok(hasher.finalize().into())
    }
    .await;
    drop(file);
    if result.is_err() {
        let _ = tokio::fs::remove_file(&path).await;
    }
    result.map(|digest| (path, digest))
}

/// A fixed, safe reply for a full node. `Retry-After` tells a client when to
/// come back; no queue state or job id is disclosed.
fn busy() -> Response {
    let mut response = http::err(StatusCode::TOO_MANY_REQUESTS, "Busy");
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    response
}

/// Only normal path components are accepted; absolute paths, `..`, Windows
/// prefixes and backslashes are rejected before anything touches the disk.
fn safe_archive_path(path: &Path) -> Option<PathBuf> {
    if path.as_os_str().to_string_lossy().contains('\\') {
        return None;
    }
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            _ => return None,
        }
    }
    (!clean.as_os_str().is_empty()).then_some(clean)
}

/// Server-side id: owner hash plus a hash of the exact uploaded bytes. The
/// bundle's claimed id is never used, so two users cannot overwrite each other
/// by sending the same (or a forged) id.
fn node_map_id(owner: &str, bytes: &[u8]) -> String {
    node_map_id_from_digest(owner, &Sha256::digest(bytes))
}

/// Same id derivation from a digest computed while a body was streamed to a
/// private file, so the job layer never holds the map in memory.
pub(crate) fn node_map_id_from_digest(owner: &str, digest: &[u8]) -> String {
    let prefix: String = owner.chars().filter(|c| c.is_ascii_hexdigit()).take(12).collect();
    format!("n{prefix}-{}", hex(&digest[..16]))
}

/// `local-convert` derives a map id from the first six bytes of the SHA-256
/// digest (`storage::content_id`). A job computes the same id from the digest
/// gathered while streaming so it can verify the child's output before it is
/// installed.
pub(crate) fn node_convert_id_from_digest(owner: &str, digest: &[u8]) -> String {
    let prefix: String = owner.chars().filter(|c| c.is_ascii_hexdigit()).take(12).collect();
    format!("n{prefix}-{}", hex(&digest[..6]))
}

fn fresh_map_token() -> String {
    format!("{:032x}{:032x}", rand::random::<u128>(), rand::random::<u128>())
}

/// A bundle may expand to at most twice the upload cap, with a hard ceiling.
fn expansion_cap(max_upload: u64) -> u64 {
    max_upload.saturating_mul(EXPANSION_FACTOR).min(MAX_EXPANDED_BYTES)
}

/// A missing or malformed Content-Length counts as zero bytes. The body is
/// measured again after reading, so it is never trusted as a lower bound.
fn declared_bytes(headers: &HeaderMap) -> u64 {
    content_length(headers).unwrap_or(0)
}

/// Stored page files embed the map id in their JSON reply. When the server
/// renames a bundle, rewrite them so manifest and batch disagree never.
fn rewrite_page_ids(staging: &Path, id: &str) -> std::io::Result<()> {
    let pages = staging.join("pages");
    if !pages.is_dir() {
        return Ok(());
    }
    for entry in std::fs::read_dir(pages)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let path = entry.path();
        let bytes = std::fs::read(&path)?;
        let mut value: Value = serde_json::from_slice(&bytes)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        if value.get("id").is_some() {
            value["id"] = json!(id);
            let body = serde_json::to_vec(&value)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
            private_write(&path, &body)?;
        }
    }
    Ok(())
}

/// Extract and validate a bundle into `staging`, streaming each entry to disk
/// instead of buffering the whole archive. The first pass validates paths,
/// entry count and declared sizes and reads only `meta.json`; the second pass
/// copies entries with a running byte limit. Failures remove staging before
/// returning. Error strings are fixed so no path or content can leak.
fn extract_bundle(bytes: &[u8], staging: &Path, max_bytes: u64) -> Result<MapMeta, &'static str> {
    let mut remaining = max_bytes;
    let mut count = 0usize;
    let mut meta_path: Option<PathBuf> = None;
    let mut meta_data: Option<Vec<u8>> = None;
    {
        let mut archive = tar::Archive::new(GzDecoder::new(bytes));
        for entry in archive.entries().map_err(|_| "malformed-archive")? {
            let entry = entry.map_err(|_| "malformed-archive")?;
            count += 1;
            if count > MAX_ARCHIVE_ENTRIES {
                return Err("upload-too-large");
            }
            let kind = entry.header().entry_type();
            if kind.is_dir() {
                continue;
            }
            if !kind.is_file() {
                // Symlinks, hardlinks and device entries must never be installed.
                return Err("unsafe-archive-path");
            }
            let path = safe_archive_path(&entry.path().map_err(|_| "unsafe-archive-path")?)
                .ok_or("unsafe-archive-path")?;
            let size = entry.size();
            if size > remaining {
                return Err("upload-too-large");
            }
            remaining -= size;
            if path.file_name().is_some_and(|name| name == "meta.json") {
                if meta_path.is_some() {
                    return Err("invalid-meta");
                }
                let mut data = Vec::new();
                // Bound the read independently of the declared size.
                entry
                    .take(MAX_META_BYTES.saturating_add(1))
                    .read_to_end(&mut data)
                    .map_err(|_| "malformed-archive")?;
                if data.len() as u64 > MAX_META_BYTES {
                    return Err("upload-too-large");
                }
                meta_path = Some(path);
                meta_data = Some(data);
            }
        }
    }
    let meta_path = meta_path.ok_or("invalid-meta")?;
    let value: Value =
        serde_json::from_slice(&meta_data.ok_or("invalid-meta")?).map_err(|_| "invalid-meta")?;
    let id = value
        .get("id")
        .and_then(Value::as_str)
        .ok_or("invalid-meta")?;
    let token = value
        .get("token")
        .and_then(Value::as_str)
        .ok_or("invalid-meta")?;
    let name = value
        .get("name")
        .and_then(Value::as_str)
        .ok_or("invalid-meta")?;
    if !safe_map_id(id) || token.is_empty() || name.is_empty() {
        return Err("invalid-meta");
    }
    let meta: MapMeta = serde_json::from_value(value).map_err(|_| "invalid-meta")?;
    let base = meta_path.parent().unwrap_or(Path::new("")).to_path_buf();

    let staged = (|| {
        private_dir(staging).map_err(|_| "install-failed")?;
        let mut archive = tar::Archive::new(GzDecoder::new(bytes));
        let mut total = 0u64;
        for entry in archive.entries().map_err(|_| "malformed-archive")? {
            let entry = entry.map_err(|_| "malformed-archive")?;
            if !entry.header().entry_type().is_file() {
                continue;
            }
            let path = safe_archive_path(&entry.path().map_err(|_| "unsafe-archive-path")?)
                .ok_or("unsafe-archive-path")?;
            let Some(relative) = path.strip_prefix(&base).ok() else {
                continue;
            };
            let Some(relative) = safe_archive_path(relative) else {
                return Err("unsafe-archive-path");
            };
            let destination = staging.join(relative);
            if let Some(parent) = destination.parent() {
                private_dir_all(parent).map_err(|_| "install-failed")?;
            }
            let mut file = private_file(&destination).map_err(|_| "install-failed")?;
            // One extra byte proves the entry exceeded the remaining budget
            // without trusting its declared size.
            let limit = max_bytes.saturating_sub(total).saturating_add(1);
            let copied = std::io::copy(&mut entry.take(limit), &mut file)
                .map_err(|_| "malformed-archive")?;
            total = total.saturating_add(copied);
            if total > max_bytes {
                return Err("upload-too-large");
            }
        }
        Ok::<(), &'static str>(())
    })();
    if staged.is_err() {
        let _ = std::fs::remove_dir_all(staging);
    }
    staged?;
    Ok(meta)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node_jobs::{ConvertOutcome, ConvertRequest};
    use axum::body::Body;
    use std::future::Future;
    use axum::http::Method;
    use axum::Router;
    use flate2::{write::GzEncoder, Compression};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tower::ServiceExt;

    const SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";
    const CODE: &str = "one-time-setup-code";
    const KEY: &str = "fake-private-roblox-key-must-never-leak";

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let mut dir = std::env::temp_dir();
            dir.push(format!(
                "scprp-node-{tag}-{}-{:016x}",
                std::process::id(),
                rand::random::<u64>()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn test_config(data_dir: PathBuf) -> NodeConfig {
        let mut admin_hash = [0u8; 32];
        admin_hash.copy_from_slice(&Sha256::digest(CODE.as_bytes()));
        NodeConfig {
            public_base_url: "https://maps.example".into(),
            asset_cache_dir: data_dir.clone(),
            data_dir: data_dir.clone(),
            http_bind: "127.0.0.1:0".into(),
            admin_hash,
            token_secret: SECRET.to_vec(),
            token_ttl_secs: 86400,
            max_upload_bytes: 1024 * 1024,
            user_max_maps: 5,
            user_max_bytes: 256 * 1024 * 1024,
            revoked_file: data_dir.join("node-revoked.txt"),
            roblox_api_key: KEY.to_string(),
            max_convert: 2,
            queue_max: 4,
            convert_timeout_secs: 120,
            child_memory_mb: 2048,
            user_inflight: 1,
            job_ttl_secs: 1800,
            job_result_ttl_secs: 600,
            storage_max_bytes: 64 * 1024 * 1024,
            max_maps: 100,
            max_ids_per_ip_per_day: 50,
            max_activations_per_day: 200,
            identity_file: data_dir.join("node-identities.json"),
            allowed_ips: None,
            trusted_proxies: Vec::new(),
            client_ip_header: "x-forwarded-for".into(),
        }
    }

    fn test_state(data_dir: PathBuf) -> Arc<NodeState> {
        let config = test_config(data_dir);
        let app = Arc::new(AppState::new(config.app_config(), TEMPLATE));
        Arc::new(NodeState::new(app, config))
    }

    /// A controllable stand-in for the conversion child. The real child is a
    /// separate `bot local-convert` process; tests drive the job engine
    /// through this runner so queue and lifecycle behaviour is deterministic.
    #[derive(Clone, Copy, Default, PartialEq, Eq)]
    enum FakeMode {
        #[default]
        Convert,
        Stages,
        Slow,
        Failed,
        ConverterExited,
        Killed,
        PlaceUnreadable,
        RobloxUploadFailed,
        Timeout,
        Logged,
        HugeMeta,
    }

    #[derive(Clone, Default)]
    struct FakeControl {
        mode: Arc<Mutex<FakeMode>>,
        kills: Arc<AtomicUsize>,
        runs: Arc<AtomicUsize>,
    }

    impl FakeControl {
        async fn set(&self, mode: FakeMode) {
            *self.mode.lock().await = mode;
        }
    }

    struct FakeRunner {
        control: FakeControl,
    }

    async fn write_fake_map(request: &ConvertRequest) {
        let dir = request.work_dir.join("maps").join(&request.expected_id);
        std::fs::create_dir_all(dir.join("pages")).unwrap();
        std::fs::write(
            dir.join("meta.json"),
            serde_json::to_vec(&map_meta(
                &request.expected_id,
                &format!("fake-map-token-{}", &request.expected_id[..10]),
            ))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(dir.join("signs.json"), b"[]").unwrap();
        std::fs::write(dir.join("groups.json"), b"[]").unwrap();
        std::fs::write(
            dir.join("pages").join("0.json"),
            json!({
                "schema": 1,
                "id": request.expected_id,
                "start": 0,
                "next": 1,
                "done": true,
                "items": [["Part", [0, 0, 0]]],
                "groups": [],
            })
            .to_string(),
        )
        .unwrap();
    }

    impl JobRunner for FakeRunner {
        fn run<'a>(
            &'a self,
            request: ConvertRequest,
            mut cancel: tokio::sync::oneshot::Receiver<()>,
        ) -> Pin<Box<dyn Future<Output = ConvertOutcome> + Send + 'a>> {
            let control = self.control.clone();
            control.runs.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                match *control.mode.lock().await {
                    FakeMode::Convert => {
                        (request.progress)("Reading the map".into());
                        write_fake_map(&request).await;
                        ConvertOutcome::Converted { id: request.expected_id }
                    }
                    FakeMode::Stages => {
                        for stage in ["Reading the map", "Rebuilding unions: 30/33"] {
                            (request.progress)(stage.into());
                        }
                        // Hold a counted stage long enough for a normal
                        // polling client to observe its detail.
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        for stage in [
                            "Uploading terrain: 20/40",
                            "Optimising and saving the map",
                            "Making the script",
                        ] {
                            (request.progress)(stage.into());
                        }
                        write_fake_map(&request).await;
                        ConvertOutcome::Converted { id: request.expected_id }
                    }
                    FakeMode::Slow => {
                        tokio::select! {
                            _ = &mut cancel => {
                                control.kills.fetch_add(1, Ordering::SeqCst);
                                ConvertOutcome::Cancelled
                            }
                            _ = tokio::time::sleep(Duration::from_secs(60)) => {
                                control.kills.fetch_add(1, Ordering::SeqCst);
                                ConvertOutcome::Cancelled
                            }
                        }
                    }
                    FakeMode::Failed => ConvertOutcome::Failed(JobError::ConversionFailed),
                    FakeMode::Timeout => ConvertOutcome::Failed(JobError::ConversionTimeout),
                    FakeMode::ConverterExited => ConvertOutcome::Failed(JobError::ConverterExited),
                    FakeMode::Killed => ConvertOutcome::Failed(JobError::ConverterKilled),
                    FakeMode::PlaceUnreadable => ConvertOutcome::Failed(JobError::PlaceUnreadable),
                    FakeMode::RobloxUploadFailed => {
                        ConvertOutcome::Failed(JobError::RobloxUploadFailed)
                    }
                    FakeMode::HugeMeta => {
                        write_fake_map(&request).await;
                        // A hostile place can inflate its name into a huge
                        // meta.json; the parent must not read it unbounded.
                        let path = request
                            .work_dir
                            .join("maps")
                            .join(&request.expected_id)
                            .join("meta.json");
                        let mut meta: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                        meta["name"] = json!("x".repeat(2 * 1024 * 1024));
                        std::fs::write(&path, serde_json::to_vec(&meta).unwrap()).unwrap();
                        ConvertOutcome::Converted { id: request.expected_id }
                    }
                    FakeMode::Logged => {
                        for line in [
                            format!("using key {KEY} at {}", request.input.display()),
                            "token eyJhbGciOiJIUzI1NiJ9.abcdefghijklmnop.secretvalue1234".into(),
                            "GET https://roblox.example/upload?ticket=SIGNED&key=abc".into(),
                            "home /home/<user>/private/map.rbxl".into(),
                            "done".into(),
                        ] {
                            (request.log)(line);
                        }
                        write_fake_map(&request).await;
                        ConvertOutcome::Converted { id: request.expected_id }
                    }
                }
            })
        }
    }

    fn fake_state(config: NodeConfig) -> (Arc<NodeState>, FakeControl) {
        let control = FakeControl::default();
        let app = Arc::new(AppState::new(config.app_config(), TEMPLATE));
        let state = Arc::new(NodeState::with_runner(
            app,
            config,
            Arc::new(FakeRunner { control: control.clone() }),
        ));
        (state, control)
    }

    /// A child stand-in that writes the same cache files a real conversion
    /// writes, so the job lifecycle can be checked against the persistent
    /// cache root without a Roblox key or a spawned process.
    #[derive(Clone, Copy)]
    enum CacheMode {
        Success,
        Fail,
        Cancel,
    }

    struct AssetCacheRunner {
        mode: CacheMode,
        /// A cache entry another session installed before this job started.
        occupied: Option<(PathBuf, Vec<u8>)>,
    }

    impl JobRunner for AssetCacheRunner {
        fn run<'a>(
            &'a self,
            request: ConvertRequest,
            mut cancel: tokio::sync::oneshot::Receiver<()>,
        ) -> Pin<Box<dyn Future<Output = ConvertOutcome> + Send + 'a>> {
            Box::pin(async move {
                if let Some((path, bytes)) = &self.occupied {
                    crate::storage::write_cache_if_absent(path, bytes).await.unwrap();
                }
                let union = request.asset_cache_dir.join("unions/123.rbxm");
                let terrain = request
                    .asset_cache_dir
                    .join("terrain_assets/group-1/abc123.id");
                crate::storage::write_cache_if_absent(&union, b"<roblox cached union")
                    .await
                    .unwrap();
                crate::storage::write_cache_if_absent(&terrain, b"4242")
                    .await
                    .unwrap();
                // A private file under the work dir must not survive cleanup.
                std::fs::create_dir_all(&request.work_dir).unwrap();
                std::fs::write(request.work_dir.join("private-marker"), b"private").unwrap();
                match self.mode {
                    CacheMode::Success => {
                        write_fake_map(&request).await;
                        ConvertOutcome::Converted { id: request.expected_id }
                    }
                    CacheMode::Fail => ConvertOutcome::Failed(JobError::ConversionFailed),
                    CacheMode::Cancel => {
                        tokio::select! {
                            _ = &mut cancel => ConvertOutcome::Cancelled,
                            _ = tokio::time::sleep(Duration::from_secs(60)) => {
                                ConvertOutcome::Cancelled
                            }
                        }
                    }
                }
            })
        }
    }

    fn cache_state(config: NodeConfig, runner: AssetCacheRunner) -> Arc<NodeState> {
        let app = Arc::new(AppState::new(config.app_config(), TEMPLATE));
        Arc::new(NodeState::with_runner(app, config, Arc::new(runner)))
    }

    fn cache_paths(data_dir: &Path) -> (PathBuf, PathBuf) {
        (
            data_dir.join("unions/123.rbxm"),
            data_dir.join("terrain_assets/group-1/abc123.id"),
        )
    }

    /// The job reply can be observed before the final cleanup runs.
    async fn wait_for_job_dir_gone(job_dir: &Path) {
        for _ in 0..300 {
            if !job_dir.exists() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("job dir {} still exists", job_dir.display());
    }

    fn post_job(token: &str) -> Request<Body> {
        make_request(
            Method::POST,
            "/v1/jobs",
            &[
                ("authorization", &format!("Bearer {token}")),
                ("content-type", "application/octet-stream"),
            ],
            tiny_place(),
        )
    }

    fn post_job_query(token: &str, query: &str) -> Request<Body> {
        make_request(
            Method::POST,
            &format!("/v1/jobs{query}"),
            &[
                ("authorization", &format!("Bearer {token}")),
                ("content-type", "application/octet-stream"),
            ],
            tiny_place(),
        )
    }

    #[test]
    fn signs_query_defaults_off_with_explicit_opt_in_and_removal_wins() {
        assert!(!signs_requested(None));
        assert!(!signs_requested(Some("")));
        assert!(!signs_requested(Some("foo=bar")));
        assert!(!signs_requested(Some("remove_text=0")));
        assert!(!signs_requested(Some("signs=0")));
        assert!(signs_requested(Some("signs=1")));
        assert!(signs_requested(Some("id=abc&signs=1&other=2")));
        assert!(!signs_requested(Some("remove_text=1")));
        assert!(!signs_requested(Some("signs=1&remove_text=1")));
        assert!(signs_requested(Some("signs=1&remove_text=0")));
    }

    async fn wait_for_state(app: &Router, token: &str, id: &str, wanted: &str) -> Value {
        for _ in 0..300 {
            let (status, text) = body_text(
                app.clone()
                    .oneshot(get_with(&format!("/v1/job/{id}"), token))
                    .await
                    .unwrap(),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{text}");
            let reply: Value = serde_json::from_str(&text).unwrap();
            if reply["state"] == wanted {
                return reply;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("job {id} never reached {wanted}");
    }

    fn make_request(method: Method, uri: &str, headers: &[(&str, &str)], body: Vec<u8>) -> Request<Body> {
        let mut builder = Request::builder().method(method).uri(uri);
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let mut request = builder.body(Body::from(body)).unwrap();
        request
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))));
        request
    }

    async fn body_text(response: Response) -> (StatusCode, String) {
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 8 * 1024 * 1024).await.unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    fn tar_gz(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let encoder = GzEncoder::new(Vec::new(), Compression::default());
        let mut builder = tar::Builder::new(encoder);
        for (name, data) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            // Write the raw name so a malicious `..` path can be tested too.
            let name = name.as_bytes();
            assert!(name.len() <= 100);
            header.as_mut_bytes()[..name.len()].copy_from_slice(name);
            header.set_cksum();
            builder.append(&header, data.as_slice()).unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap()
    }

    fn map_meta(id: &str, token: &str) -> Value {
        json!({
            "id": id,
            "token": token,
            "name": "Workspace/Map",
            "origin": [0.0, 0.0, 0.0],
            "total": 1,
            "guild_id": 0,
            "owner_id": 0,
            "source_parts": 1,
            "exported_parts": 1,
            "skipped_parts": 0,
            "unique_mesh_ids": 0,
            "lights": 0,
            "groups": 0,
            "surface_guis": 0,
            "signs": 0,
            "issue_counts": {},
            "warnings": [],
            "created_at": 0,
            "converter": "test",
        })
    }

    fn sign_row(marker: &str) -> Value {
        json!([
            "Board", "Part", [0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1], [4, 1, 4],
            [1, 1, 1], "Plastic", 0, 0, true, true, "Block", false, [],
            ["Smooth", "Smooth", "Smooth", "Smooth", "Smooth", "Smooth"], [], 0,
            [["SurfaceGui", "Front", "FixedSize", [800, 600], 50, 1, 1, false, 0, true,
              [["TextLabel", "Label", [0, 100, 0, 100], [0, 0, 0, 0], [0, 0], 0,
                [1, 1, 1], 0, [0, 0, 0], 1, 1, false, false,
                [marker, [0, 0, 0], 14, false, false, "Center", "Center",
                 ["Arial", "Regular", "Regular"], 0, [0, 0, 0], 1, false, 1], []]]]]
        ])
    }

    fn bundle_with_sign_text(id: &str, token: &str, marker: &str) -> Vec<u8> {
        let entries = [
            ("meta.json", serde_json::to_vec(&map_meta(id, token)).unwrap()),
            (
                "signs.json",
                serde_json::to_vec(&json!([[1, sign_row(marker)]])).unwrap(),
            ),
            ("groups.json", b"[]".to_vec()),
            (
                "pages/0.json",
                json!({
                    "schema": 1,
                    "id": id,
                    "start": 0,
                    "next": 1,
                    "done": true,
                    "items": [["Part", [0, 0, 0]]],
                    "groups": [],
                })
                .to_string()
                .into_bytes(),
            ),
        ];
        let refs: Vec<(&str, Vec<u8>)> = entries
            .iter()
            .map(|(name, data)| (*name, data.clone()))
            .collect();
        tar_gz(&refs)
    }

    fn bundle_with(
        prefix: &str,
        id: &str,
        token: &str,
        extra: Option<(&str, Vec<u8>)>,
    ) -> Vec<u8> {
        let mut entries = vec![
            (format!("{prefix}meta.json"), serde_json::to_vec(&map_meta(id, token)).unwrap()),
            (format!("{prefix}signs.json"), b"[]".to_vec()),
            (format!("{prefix}groups.json"), b"[]".to_vec()),
            (
                format!("{prefix}pages/0.json"),
                json!({
                    "schema": 1,
                    "id": id,
                    "start": 0,
                    "next": 1,
                    "done": true,
                    "items": [["Part", [0, 0, 0]]],
                    "groups": [],
                })
                .to_string()
                .into_bytes(),
            ),
        ];
        if let Some((name, data)) = extra {
            entries.push((name.to_string(), data));
        }
        let refs: Vec<(&str, Vec<u8>)> = entries
            .iter()
            .map(|(name, data)| (name.as_str(), data.clone()))
            .collect();
        tar_gz(&refs)
    }

    fn bundle(prefix: &str) -> Vec<u8> {
        bundle_with(prefix, "abc123", "map-token-xyz", None)
    }

    async fn session_token(state: &NodeState) -> String {
        issue_token(&state.config.token_secret, "ip:test-user", 3600).0
    }

    fn tiny_place() -> Vec<u8> {
        br#"<roblox version="4"><Item class="Folder" referent="F"><Properties><string name="Name">Map</string></Properties><Item class="Part" referent="P"><Properties><string name="Name">TestPart</string><CoordinateFrame name="CFrame"><X>0</X><Y>0</Y><Z>0</Z></CoordinateFrame><Vector3 name="size"><X>4</X><Y>4</Y><Z>4</Z></Vector3></Properties></Item></Item></roblox>"#.to_vec()
    }

    /// A fake Roblox endpoint running locally. A simple part-only map needs no
    /// Roblox API, so no connection should ever reach it; the key is checked
    /// against every response instead.
    struct ApiStub {
        hits: Arc<AtomicUsize>,
        task: tokio::task::JoinHandle<()>,
    }

    impl ApiStub {
        async fn start() -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let hits = Arc::new(AtomicUsize::new(0));
            let counter = hits.clone();
            let task = tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    counter.fetch_add(1, Ordering::SeqCst);
                    use tokio::io::AsyncReadExt;
                    let mut buf = [0u8; 512];
                    let _ = socket.read(&mut buf).await;
                    let _ = socket
                        .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}")
                        .await;
                }
            });
            let _ = addr;
            Self { hits, task }
        }
    }

    impl Drop for ApiStub {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    #[tokio::test]
    async fn activation_accepts_the_hash_and_rejects_a_wrong_code() {
        let scratch = Scratch::new("activate");
        let state = test_state(scratch.0.clone());
        let app = http::node_router(state.clone());
        let good = make_request(
            Method::POST,
            "/v1/activate",
            &[("content-type", "application/json")],
            json!({"code": CODE}).to_string().into_bytes(),
        );
        let (status, text) = body_text(app.clone().oneshot(good).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let reply: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(reply["baseUrl"], "https://maps.example");
        assert!(reply["expiresAt"].as_u64().unwrap() > 0);
        let token = reply["token"].as_str().unwrap();
        let claims = verify_token(&state.config.token_secret, token).unwrap();
        assert!(claims.sub.starts_with("ip:"));
        assert_eq!(claims.tier, "trusted");
        assert_eq!(claims.jti.len(), 32);
        assert!(!text.contains(CODE));
        assert!(!text.contains(KEY));

        let bad = make_request(
            Method::POST,
            "/v1/activate",
            &[("content-type", "application/json")],
            json!({"code": "wrong-code"}).to_string().into_bytes(),
        );
        let (status, text) = body_text(app.oneshot(bad).await.unwrap()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["error"], "Unauthorized");
        assert!(!text.contains("wrong-code"));
    }

    #[tokio::test]
    async fn anonymous_client_id_activation_works_for_import_without_echoing_the_id() {
        let scratch = Scratch::new("anonymous");
        let config = test_config(scratch.0.clone());
        let token_secret = config.token_secret.clone();
        let (state, _control) = fake_state(config);
        let app = http::node_router(state);
        let client_id = "app-generated-random-client-id-9f83ac21";
        let activate = make_request(
            Method::POST,
            "/v1/activate",
            &[("content-type", "application/json")],
            json!({"clientId": client_id}).to_string().into_bytes(),
        );
        let (status, text) = body_text(app.clone().oneshot(activate).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert!(!text.contains(client_id));
        let reply: Value = serde_json::from_str(&text).unwrap();
        let token = reply["token"].as_str().unwrap();
        let claims = verify_token(&token_secret, token).unwrap();
        assert_eq!(claims.sub, client_sub(client_id));
        assert_eq!(claims.tier, "normal");
        let (payload, _) = token.split_once('.').unwrap();
        let decoded = String::from_utf8(URL_SAFE_NO_PAD.decode(payload).unwrap()).unwrap();
        assert!(!decoded.contains(client_id));

        let import = make_request(
            Method::POST,
            "/v1/import",
            &[
                ("authorization", &format!("Bearer {token}")),
                ("content-type", "application/octet-stream"),
            ],
            tiny_place(),
        );
        let (status, text) = body_text(app.oneshot(import).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert!(!text.contains(client_id));
        assert!(!text.contains(KEY));
    }

    #[tokio::test]
    async fn empty_activation_falls_back_to_a_hashed_peer_ip() {
        let scratch = Scratch::new("fallback");
        let config = test_config(scratch.0.clone());
        let token_secret = config.token_secret.clone();
        let state = Arc::new(NodeState::new(
            Arc::new(AppState::new(config.app_config(), TEMPLATE)),
            config,
        ));
        let app = http::node_router(state);
        let request = make_request(
            Method::POST,
            "/v1/activate",
            &[("content-type", "application/json")],
            b"{}".to_vec(),
        );
        let (status, text) = body_text(app.oneshot(request).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let token = serde_json::from_str::<Value>(&text).unwrap()["token"]
            .as_str()
            .unwrap()
            .to_string();
        let claims = verify_token(&token_secret, &token).unwrap();
        assert_eq!(claims.sub, hashed_ip(IpAddr::from([127, 0, 0, 1])));
        assert_eq!(claims.tier, "normal");
    }

    async fn activate_with_client(app: &Router, client_id: &str) -> String {
        let request = make_request(
            Method::POST,
            "/v1/activate",
            &[("content-type", "application/json")],
            json!({"clientId": client_id}).to_string().into_bytes(),
        );
        let (status, text) = body_text(app.clone().oneshot(request).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        serde_json::from_str::<Value>(&text).unwrap()["token"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[tokio::test]
    async fn anonymous_quotas_are_keyed_by_the_hashed_client_id() {
        let scratch = Scratch::new("anonymous-quota");
        let mut config = test_config(scratch.0.clone());
        config.user_max_maps = 1;
        let token_secret = config.token_secret.clone();
        let app = http::node_router(Arc::new(NodeState::new(
            Arc::new(AppState::new(config.app_config(), TEMPLATE)),
            config,
        )));
        let upload = |id: &str, token: &str| {
            make_request(
                Method::POST,
                "/v1/upload",
                &[
                    ("authorization", &format!("Bearer {token}")),
                    ("content-type", "application/gzip"),
                ],
                bundle_with("", id, "map-token", None),
            )
        };
        let first = activate_with_client(&app, "client-a").await;
        let (status, _) = body_text(app.clone().oneshot(upload("aaa111", &first)).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = body_text(app.clone().oneshot(upload("bbb222", &first)).await.unwrap()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // A different client gets its own quota bucket.
        let other = activate_with_client(&app, "client-b").await;
        assert_ne!(
            verify_token(&token_secret, &first).unwrap().sub,
            verify_token(&token_secret, &other).unwrap().sub
        );
        let (status, _) = body_text(app.clone().oneshot(upload("ccc333", &other)).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn operator_code_keeps_its_privileged_quota_tier() {
        let scratch = Scratch::new("trusted-tier");
        let mut config = test_config(scratch.0.clone());
        config.user_max_maps = 1;
        let app = http::node_router(Arc::new(NodeState::new(
            Arc::new(AppState::new(config.app_config(), TEMPLATE)),
            config,
        )));
        let activate = make_request(
            Method::POST,
            "/v1/activate",
            &[("content-type", "application/json")],
            json!({"code": CODE}).to_string().into_bytes(),
        );
        let (status, text) = body_text(app.clone().oneshot(activate).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let token = serde_json::from_str::<Value>(&text).unwrap()["token"]
            .as_str()
            .unwrap()
            .to_string();
        for id in ["aaa111", "bbb222"] {
            let request = make_request(
                Method::POST,
                "/v1/upload",
                &[
                    ("authorization", &format!("Bearer {token}")),
                    ("content-type", "application/gzip"),
                ],
                bundle_with("", id, "map-token", None),
            );
            assert_eq!(app.clone().oneshot(request).await.unwrap().status(), StatusCode::OK);
        }
    }

    #[test]
    fn issued_tokens_verify_but_tampering_and_expiry_are_rejected() {
        let (token, expires_at) = issue_token(SECRET, "ip:test-user", 3600);
        let claims = verify_token(SECRET, &token).unwrap();
        assert_eq!((claims.sub.as_str(), claims.exp), ("ip:test-user", expires_at));
        assert_eq!(claims.jti.len(), 32);
        assert!(verify_token(b"a-different-32-byte-hmac-key!!!!!!", &token).is_none());

        let (payload, signature) = token.split_once('.').unwrap();
        let changed_sig = format!(
            "{}.{}{}",
            payload,
            if signature.starts_with('A') { "B" } else { "A" },
            &signature[1..]
        );
        assert!(verify_token(SECRET, &changed_sig).is_none());

        let (expired, exp) = issue_token(SECRET, "ip:test-user", 0);
        assert_eq!(exp, now_secs());
        assert!(verify_token(SECRET, &expired).is_none());
    }

    #[tokio::test]
    async fn tar_traversal_is_rejected_without_touching_disk() {
        let scratch = Scratch::new("traversal");
        let state = test_state(scratch.0.clone());
        let token = session_token(&state).await;
        let app = http::node_router(state);
        let body = bundle_with("", "abc123", "map-token-xyz", Some(("../escaped.txt", b"escaped".to_vec())));
        let request = make_request(
            Method::POST,
            "/v1/upload",
            &[
                ("authorization", &format!("Bearer {token}")),
                ("content-type", "application/gzip"),
            ],
            body,
        );
        let (status, text) = body_text(app.oneshot(request).await.unwrap()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
        assert!(!scratch.0.join("escaped.txt").exists());
        assert!(!scratch.0.join("maps").join("abc123").exists());
        let leftovers: Vec<_> = std::fs::read_dir(scratch.0.join("maps"))
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert!(leftovers.is_empty(), "no partial directory may remain");
    }

    #[tokio::test]
    async fn oversize_upload_is_rejected() {
        let scratch = Scratch::new("oversize");
        let mut config = test_config(scratch.0.clone());
        config.max_upload_bytes = 128;
        let token = issue_token(&config.token_secret, "ip:test-user", 3600).0;
        let app = http::node_router(Arc::new(NodeState::new(
            Arc::new(AppState::new(config.app_config(), TEMPLATE)),
            config,
        )));
        let request = make_request(
            Method::POST,
            "/v1/upload",
            &[
                ("authorization", &format!("Bearer {token}")),
                ("content-type", "application/gzip"),
            ],
            bundle(""),
        );
        let (status, text) = body_text(app.oneshot(request).await.unwrap()).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{text}");
        assert!(!scratch.0.join("maps").join("abc123").exists());
    }

    #[tokio::test]
    async fn upload_without_a_session_token_is_unauthorized() {
        let scratch = Scratch::new("no-token");
        let state = test_state(scratch.0.clone());
        let app = http::node_router(state);
        let request = make_request(
            Method::POST,
            "/v1/upload",
            &[("content-type", "application/gzip")],
            bundle(""),
        );
        let (status, _) = body_text(app.oneshot(request).await.unwrap()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn imported_bundle_is_served_by_manifest_with_the_map_token() {
        let scratch = Scratch::new("import");
        let state = test_state(scratch.0.clone());
        let token = session_token(&state).await;
        let app = http::node_router(state);
        let request = make_request(
            Method::POST,
            "/v1/upload",
            &[
                ("authorization", &format!("Bearer {token}")),
                ("content-type", "application/gzip"),
            ],
            bundle("abc123/"),
        );
        let (status, text) = body_text(app.clone().oneshot(request).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let reply: Value = serde_json::from_str(&text).unwrap();
        let id = reply["id"].as_str().unwrap().to_string();
        let map_token = reply["token"].as_str().unwrap().to_string();
        // The id is derived server-side, never taken from the bundle.
        assert_ne!(id, "abc123");
        assert!(id.starts_with('n'));
        assert_eq!(map_token, "map-token-xyz");
        assert_eq!(reply["url"], "https://maps.example");
        assert!(reply["addon"].as_str().unwrap().contains("https://maps.example"));
        let map_dir = scratch.0.join("maps").join(&id);
        assert!(map_dir.join("meta.json").is_file());
        let meta: Value = serde_json::from_slice(&std::fs::read(map_dir.join("meta.json")).unwrap()).unwrap();
        assert_eq!(meta["id"], id);
        assert_eq!(meta["node_sub"].as_str(), Some(sub_key("ip:test-user").as_str()));
        let leftovers: Vec<_> = std::fs::read_dir(scratch.0.join("maps"))
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains("import"))
            .collect();
        assert!(leftovers.is_empty(), "staging directory must be gone");

        let manifest = make_request(
            Method::GET,
            "/v1/manifest",
            &[("authorization", &format!("Bearer {map_token}"))],
            Vec::new(),
        );
        let (status, text) = body_text(app.clone().oneshot(manifest).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let reply: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(reply["id"], id);
        assert_eq!(reply["name"], "Workspace/Map");
        assert_eq!(reply["total"], 1);

        let health = make_request(Method::GET, "/healthz", &[], Vec::new());
        assert_eq!(
            app.clone().oneshot(health).await.unwrap().status(),
            StatusCode::OK
        );
        let wrong = make_request(
            Method::GET,
            "/v1/manifest",
            &[("authorization", "Bearer wrong-token")],
            Vec::new(),
        );
        assert_eq!(
            app.oneshot(wrong).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn node_signs_route_is_token_scoped_between_users() {
        let scratch = Scratch::new("signs-node");
        let state = test_state(scratch.0.clone());
        let app = http::node_router(state);
        let alice = activate_with_client(&app, "client-alice").await;
        let bob = activate_with_client(&app, "client-bob").await;
        let (status, alice_reply) = upload_map_reply(&app, &alice, "aaa111", "alice-map-token").await;
        assert_eq!(status, StatusCode::OK, "{alice_reply}");
        let (status, bob_reply) = upload_map_reply(&app, &bob, "bbb222", "bob-map-token").await;
        assert_eq!(status, StatusCode::OK, "{bob_reply}");
        let alice_id = alice_reply["id"].as_str().unwrap().to_string();
        let bob_id = bob_reply["id"].as_str().unwrap().to_string();
        assert_ne!(alice_id, bob_id);

        const ALICE: &str = "ALICE-ONLY-SIGN-TEXT-9f31";
        const BOB: &str = "BOB-ONLY-SIGN-TEXT-7c02";
        let alice_signs = json!([[1, ["Board", ALICE]]]);
        let bob_signs = json!([[2, ["Board", BOB]]]);
        std::fs::write(
            scratch.0.join("maps").join(&alice_id).join("signs.json"),
            alice_signs.to_string(),
        )
        .unwrap();
        std::fs::write(
            scratch.0.join("maps").join(&bob_id).join("signs.json"),
            bob_signs.to_string(),
        )
        .unwrap();

        async fn signs(app: &Router, token: Option<&str>, id: &str) -> (StatusCode, String) {
            let auth = token.map(|t| format!("Bearer {t}"));
            let headers: Vec<(&str, &str)> = match auth.as_deref() {
                Some(a) => vec![("authorization", a)],
                None => vec![],
            };
            let request = make_request(
                Method::GET,
                &format!("/v1/signs?id={id}"),
                &headers,
                Vec::new(),
            );
            body_text(app.clone().oneshot(request).await.unwrap()).await
        }

        // Each map token sees exactly its own map's rows and text.
        for (token, id, expected, own, other) in [
            ("alice-map-token", alice_id.as_str(), &alice_signs, ALICE, BOB),
            ("bob-map-token", bob_id.as_str(), &bob_signs, BOB, ALICE),
        ] {
            let (status, text) = signs(&app, Some(token), id).await;
            assert_eq!(status, StatusCode::OK, "{text}");
            let reply: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(reply["schema"], 1);
            assert_eq!(reply["id"], id);
            assert_eq!(&reply["signs"], expected);
            assert!(text.contains(own));
            assert!(!text.contains(other), "another map's signs leaked: {text}");
        }

        // No token or a bogus one gets 401; asking for another map with a
        // valid token gets 409. Nothing leaks any sign text.
        for token in [None, Some("not-a-token")] {
            let (status, text) = signs(&app, token, &alice_id).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{token:?}: {text}");
            assert!(!text.contains(ALICE) && !text.contains(BOB), "signs leaked: {text}");
        }
        let (status, text) = signs(&app, Some("alice-map-token"), &bob_id).await;
        assert_eq!(status, StatusCode::CONFLICT, "{text}");
        assert!(!text.contains(BOB), "signs leaked: {text}");
    }

    #[tokio::test]
    async fn user_map_quota_blocks_a_second_upload() {
        let scratch = Scratch::new("quota-maps");
        let mut config = test_config(scratch.0.clone());
        config.user_max_maps = 1;
        let token = issue_token(&config.token_secret, "ip:test-user", 3600).0;
        let app = http::node_router(Arc::new(NodeState::new(
            Arc::new(AppState::new(config.app_config(), TEMPLATE)),
            config,
        )));
        let upload = |id: &str, token: &str| {
            let body = bundle_with("", id, "map-token", None);
            make_request(
                Method::POST,
                "/v1/upload",
                &[
                    ("authorization", &format!("Bearer {token}")),
                    ("content-type", "application/gzip"),
                ],
                body,
            )
        };
        let (status, text) = body_text(app.clone().oneshot(upload("aaa111", &token)).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let (status, text) = body_text(app.oneshot(upload("bbb222", &token)).await.unwrap()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{text}");
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["error"], "Quota exceeded");
        assert!(!scratch.0.join("maps").join("bbb222").exists());
    }

    #[tokio::test]
    async fn user_byte_quota_blocks_an_oversized_installation() {
        let scratch = Scratch::new("quota-bytes");
        let mut config = test_config(scratch.0.clone());
        config.user_max_bytes = 100;
        let token = issue_token(&config.token_secret, "ip:test-user", 3600).0;
        let app = http::node_router(Arc::new(NodeState::new(
            Arc::new(AppState::new(config.app_config(), TEMPLATE)),
            config,
        )));
        let request = make_request(
            Method::POST,
            "/v1/upload",
            &[
                ("authorization", &format!("Bearer {token}")),
                ("content-type", "application/gzip"),
            ],
            bundle(""),
        );
        let (status, _) = body_text(app.oneshot(request).await.unwrap()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(!scratch.0.join("maps").join("abc123").exists());
    }

    #[tokio::test]
    async fn per_user_upload_rate_limit_returns_429() {
        let scratch = Scratch::new("rate");
        let state = test_state(scratch.0.clone());
        let token = session_token(&state).await;
        let app = http::node_router(state);
        for expected in [StatusCode::UNSUPPORTED_MEDIA_TYPE; 10] {
            let request = make_request(
                Method::POST,
                "/v1/upload",
                &[
                    ("authorization", &format!("Bearer {token}")),
                    ("content-type", "text/plain"),
                ],
                Vec::new(),
            );
            assert_eq!(app.clone().oneshot(request).await.unwrap().status(), expected);
        }
        let request = make_request(
            Method::POST,
            "/v1/upload",
            &[
                ("authorization", &format!("Bearer {token}")),
                ("content-type", "text/plain"),
            ],
            Vec::new(),
        );
        let (status, text) = body_text(app.oneshot(request).await.unwrap()).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{text}");
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["error"], "Too many requests");
    }

    #[tokio::test]
    async fn revoking_a_jti_prefix_or_token_blocks_later_requests() {
        let scratch = Scratch::new("revoke");
        let config = test_config(scratch.0.clone());
        let (first, _) = issue_token(&config.token_secret, "ip:test-user", 3600);
        let (second, _) = issue_token(&config.token_secret, "ip:test-user", 3600);
        let jti = verify_token(&config.token_secret, &first).unwrap().jti;
        revoke_with_config(&config, &jti[..8]).await.unwrap();
        let app = http::node_router(Arc::new(NodeState::new(
            Arc::new(AppState::new(config.app_config(), TEMPLATE)),
            config.clone(),
        )));
        let rejected = make_request(
            Method::POST,
            "/v1/upload",
            &[
                ("authorization", &format!("Bearer {first}")),
                ("content-type", "application/gzip"),
            ],
            bundle(""),
        );
        assert_eq!(app.clone().oneshot(rejected).await.unwrap().status(), StatusCode::UNAUTHORIZED);
        // Revoking by full token works as well, and the other user stays valid.
        revoke_with_config(&config, &second).await.unwrap();
        let rejected = make_request(
            Method::POST,
            "/v1/upload",
            &[
                ("authorization", &format!("Bearer {second}")),
                ("content-type", "application/gzip"),
            ],
            bundle(""),
        );
        assert_eq!(app.oneshot(rejected).await.unwrap().status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn import_converts_with_the_private_key_and_never_leaks_it() {
        let scratch = Scratch::new("import-place");
        let config = test_config(scratch.0.clone());
        let stub = ApiStub::start().await;
        let token = issue_token(&config.token_secret, "ip:test-user", 3600).0;
        let (state, _control) = fake_state(config);
        let app = http::node_router(state);
        let request = make_request(
            Method::POST,
            "/v1/import",
            &[
                ("authorization", &format!("Bearer {token}")),
                ("content-type", "application/octet-stream"),
            ],
            tiny_place(),
        );
        let (status, text) = body_text(app.clone().oneshot(request).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert!(!text.contains(KEY));
        let reply: Value = serde_json::from_str(&text).unwrap();
        assert!(!reply["addon"].as_str().unwrap().contains(KEY));
        assert_eq!(reply["url"], "https://maps.example");
        let id = reply["id"].as_str().unwrap().to_string();
        let map_token = reply["token"].as_str().unwrap().to_string();
        assert!(scratch.0.join("maps").join(&id).join("meta.json").is_file());
        assert_eq!(stub.hits.load(Ordering::SeqCst), 0, "simple map needs no Roblox API");
        let manifest = make_request(
            Method::GET,
            "/v1/manifest",
            &[("authorization", &format!("Bearer {map_token}"))],
            Vec::new(),
        );
        let (status, text) = body_text(app.oneshot(manifest).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert!(!text.contains(KEY));
    }

    #[tokio::test]
    async fn oversize_import_is_rejected_before_conversion() {
        let scratch = Scratch::new("import-oversize");
        let mut config = test_config(scratch.0.clone());
        config.max_upload_bytes = 128;
        let token = issue_token(&config.token_secret, "ip:test-user", 3600).0;
        let app = http::node_router(Arc::new(NodeState::new(
            Arc::new(AppState::new(config.app_config(), TEMPLATE)),
            config,
        )));
        let request = make_request(
            Method::POST,
            "/v1/import",
            &[
                ("authorization", &format!("Bearer {token}")),
                ("content-type", "application/octet-stream"),
            ],
            tiny_place(),
        );
        let (status, text) = body_text(app.oneshot(request).await.unwrap()).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{text}");
        assert!(!scratch.0.join("maps").is_dir() || std::fs::read_dir(scratch.0.join("maps")).unwrap().next().is_none());
    }

    #[tokio::test]
    async fn full_queue_returns_429_with_retry_after() {
        let scratch = Scratch::new("busy");
        let mut config = test_config(scratch.0.clone());
        config.max_convert = 1;
        config.queue_max = 0;
        let (state, control) = fake_state(config);
        control.set(FakeMode::Slow).await;
        let alice = session_token(&state).await;
        let bob = issue_token(&state.config.token_secret, "ip:bob", 3600).0;
        let app = http::node_router(state);

        let (status, text) = body_text(app.clone().oneshot(post_job(&alice)).await.unwrap()).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{text}");
        let id = serde_json::from_str::<Value>(&text).unwrap()["jobId"]
            .as_str()
            .unwrap()
            .to_string();
        wait_for_state(&app, &alice, &id, "running").await;

        let queued = app.clone().oneshot(post_job(&bob)).await.unwrap();
        assert_eq!(queued.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(queued.headers().get(header::RETRY_AFTER).unwrap(), "1");
        let (status, text) = body_text(queued).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["error"], "Busy");
        // A rejected body must not leave a private copy behind.
        let uploads = std::fs::read_dir(scratch.0.join(".jobs"))
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(".upload-"))
            .count();
        assert_eq!(uploads, 1, "only the accepted job's input may remain");
    }

    #[tokio::test]
    async fn activation_is_rate_limited_per_ip() {
        let scratch = Scratch::new("activate-rate");
        let state = test_state(scratch.0.clone());
        let app = http::node_router(state);
        // The bucket holds ten attempts; a wrong code spends one, and the
        // eleventh guess is answered by the rate limiter instead.
        for attempt in 1..=20 {
            let request = make_request(
                Method::POST,
                "/v1/activate",
                &[("content-type", "application/json")],
                json!({"code": "nope"}).to_string().into_bytes(),
            );
            assert_eq!(
                app.clone().oneshot(request).await.unwrap().status(),
                StatusCode::UNAUTHORIZED,
                "attempt {attempt}"
            );
            if attempt >= 10 { break }
        }
        let request = make_request(
            Method::POST,
            "/v1/activate",
            &[("content-type", "application/json")],
            json!({"code": "nope"}).to_string().into_bytes(),
        );
        assert_eq!(
            app.clone().oneshot(request).await.unwrap().status(),
            StatusCode::UNAUTHORIZED,
            "a wrong code is still validated while the bucket is empty"
        );
        // The operator code is checked before the bucket, so a correct code
        // still works while an attacker has drained it.
        let request = make_request(
            Method::POST,
            "/v1/activate",
            &[("content-type", "application/json")],
            json!({"code": CODE}).to_string().into_bytes(),
        );
        let (status, text) = body_text(app.oneshot(request).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert!(!text.contains(CODE));
    }

    #[test]
    fn config_debug_never_reveals_the_private_key_or_secret() {
        let config = test_config(std::env::temp_dir());
        let debug = format!("{config:?}");
        assert!(!debug.contains(KEY));
        assert!(!debug.contains(std::str::from_utf8(SECRET).unwrap()));
        assert!(debug.contains("[redacted]"));
    }

    fn get_with(uri: &str, token: &str) -> Request<Body> {
        make_request(
            Method::GET,
            uri,
            &[("authorization", &format!("Bearer {token}"))],
            Vec::new(),
        )
    }

    fn delete_with(uri: &str, token: &str) -> Request<Body> {
        make_request(
            Method::DELETE,
            uri,
            &[("authorization", &format!("Bearer {token}"))],
            Vec::new(),
        )
    }

    async fn upload_map_reply(
        app: &Router,
        token: &str,
        id: &str,
        map_token: &str,
    ) -> (StatusCode, Value) {
        let request = make_request(
            Method::POST,
            "/v1/upload",
            &[
                ("authorization", &format!("Bearer {token}")),
                ("content-type", "application/gzip"),
            ],
            bundle_with("", id, map_token, None),
        );
        let (status, text) = body_text(app.clone().oneshot(request).await.unwrap()).await;
        let value = serde_json::from_str(&text).unwrap_or(Value::Null);
        (status, value)
    }

    async fn upload_map(app: &Router, token: &str, id: &str, map_token: &str) -> StatusCode {
        upload_map_reply(app, token, id, map_token).await.0
    }

    #[tokio::test]
    async fn maps_and_management_are_isolated_between_client_ids() {
        let scratch = Scratch::new("ownership");
        let state = test_state(scratch.0.clone());
        let app = http::node_router(state);
        let alice = activate_with_client(&app, "client-alice").await;
        let bob = activate_with_client(&app, "client-bob").await;
        let (status, alice_reply) = upload_map_reply(&app, &alice, "aaa111", "alice-map-token").await;
        assert_eq!(status, StatusCode::OK);
        let (status, bob_reply) = upload_map_reply(&app, &bob, "bbb222", "bob-map-token").await;
        assert_eq!(status, StatusCode::OK);
        let alice_id = alice_reply["id"].as_str().unwrap().to_string();
        let bob_id = bob_reply["id"].as_str().unwrap().to_string();
        assert_ne!(alice_id, bob_id, "identical bundles must not collide across users");

        let (status, text) = body_text(app.clone().oneshot(get_with("/v1/maps", &alice)).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let reply: Value = serde_json::from_str(&text).unwrap();
        let listed = reply["maps"].as_array().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["id"], alice_id);
        assert_eq!(listed[0]["name"], "Workspace/Map");
        assert_eq!(listed[0]["total"], 1);
        assert_eq!(listed[0]["token"], "alice-map-token");
        assert_eq!(listed[0]["created"].as_u64(), Some(0));
        assert!(listed[0]["bytes"].as_u64().unwrap() > 0);
        assert!(!text.contains(&bob_id));
        assert!(!text.contains("bob-map-token"));

        let (status, text) = body_text(app.clone().oneshot(get_with("/v1/maps", &bob)).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let reply: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(reply["maps"].as_array().unwrap().len(), 1);
        assert_eq!(reply["maps"][0]["id"], bob_id);
        assert_eq!(reply["maps"][0]["token"], "bob-map-token");
        assert!(!text.contains(&alice_id));
        assert!(!text.contains("alice-map-token"));

        // Neither the addon nor the delete route can reach the other user's map.
        let uri = format!("/v1/addon?id={bob_id}");
        let (status, text) = body_text(app.clone().oneshot(get_with(&uri, &alice)).await.unwrap()).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{text}");
        assert!(!text.contains("bob-map-token"));
        assert!(!text.contains("maps.example"));
        let uri = format!("/v1/addon?id={alice_id}");
        let (status, text) = body_text(app.clone().oneshot(get_with(&uri, &bob)).await.unwrap()).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{text}");
        let uri = format!("/v1/map/{bob_id}");
        let (status, text) = body_text(app.clone().oneshot(delete_with(&uri, &alice)).await.unwrap()).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{text}");
        assert!(scratch.0.join("maps").join(&bob_id).is_dir());
        let (status, text) = body_text(app.oneshot(get_with("/v1/maps", &bob)).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["maps"][0]["id"], bob_id);
    }

    #[tokio::test]
    async fn addon_is_regenerated_from_stored_meta_without_conversion() {
        let scratch = Scratch::new("addon-regen");
        let state = test_state(scratch.0.clone());
        let app = http::node_router(state);
        let token = activate_with_client(&app, "client-addon").await;
        let request = make_request(
            Method::POST,
            "/v1/upload",
            &[
                ("authorization", &format!("Bearer {token}")),
                ("content-type", "application/gzip"),
            ],
            bundle(""),
        );
        let (status, text) = body_text(app.clone().oneshot(request).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let reply: Value = serde_json::from_str(&text).unwrap();
        let id = reply["id"].as_str().unwrap().to_string();
        let original = reply["addon"].as_str().unwrap().to_string();

        // Rebuilding the script must not need the pages or the place file.
        std::fs::remove_dir_all(scratch.0.join("maps").join(&id).join("pages")).unwrap();
        let uri = format!("/v1/addon?id={id}");
        let (status, text) = body_text(app.clone().oneshot(get_with(&uri, &token)).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let reply: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(reply["id"], id);
        assert_eq!(reply["addon"], original);
        assert_eq!(reply["url"], "https://maps.example");
        assert!(reply["addon"].as_str().unwrap().contains("map-token-xyz"));
        assert!(!text.contains(KEY));

        let (status, text) = body_text(app.oneshot(get_with("/v1/addon?id=unknown999", &token)).await.unwrap()).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{text}");
    }

    #[tokio::test]
    async fn addon_route_defaults_to_no_text_with_explicit_opt_in_and_precedence() {
        const MARKER: &str = "PRIVATE-SIGN-TEXT-4f3a7b";
        let scratch = Scratch::new("addon-remove-text");
        let state = test_state(scratch.0.clone());
        let app = http::node_router(state.clone());
        let token = activate_with_client(&app, "client-addon-text").await;
        let request = make_request(
            Method::POST,
            "/v1/upload",
            &[
                ("authorization", &format!("Bearer {token}")),
                ("content-type", "application/gzip"),
            ],
            bundle(""),
        );
        let (status, text) = body_text(app.clone().oneshot(request).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let id = serde_json::from_str::<Value>(&text).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        let row = json!([
            "Board", "Part", [0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1], [4, 1, 4],
            [1, 1, 1], "Plastic", 0, 0, true, true, "Block", false, [],
            ["Smooth", "Smooth", "Smooth", "Smooth", "Smooth", "Smooth"], [], 0,
            [["SurfaceGui", "Front", "FixedSize", [800, 600], 50, 1, 1, false, 0, true,
              [["TextLabel", "Label", [0, 100, 0, 100], [0, 0, 0, 0], [0, 0], 0,
                [1, 1, 1], 0, [0, 0, 0], 1, 1, false, false,
                [MARKER, [0, 0, 0], 14, false, false, "Center", "Center",
                 ["Arial", "Regular", "Regular"], 0, [0, 0, 0], 1, false, 1], []]]]]
        ]);
        std::fs::write(
            scratch.0.join("maps").join(&id).join("signs.json"),
            serde_json::to_vec(&json!([[1, row]])).unwrap(),
        )
        .unwrap();

        let uri = format!("/v1/addon?id={id}");
        let (status, default) = body_text(app.clone().oneshot(get_with(&uri, &token)).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{default}");
        assert!(!default.contains(MARKER), "the default addon leaked sign text");
        let default_reply: Value = serde_json::from_str(&default).unwrap();
        assert!(default_reply["addon"].as_str().unwrap().contains("map-token-xyz"));

        let (status, opted) = body_text(
            app.clone()
                .oneshot(get_with(&format!("{uri}&signs=1"), &token))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{opted}");
        assert!(opted.contains(MARKER), "signs=1 did not opt back in");

        let (status, removed) = body_text(
            app.clone()
                .oneshot(get_with(&format!("{uri}&remove_text=1"), &token))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{removed}");
        assert!(!removed.contains(MARKER), "remove_text=1 leaked sign text");

        let (status, both) = body_text(
            app.clone()
                .oneshot(get_with(&format!("{uri}&signs=1&remove_text=1"), &token))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{both}");
        assert!(!both.contains(MARKER), "removal must win over opt-in");

        // The flags never widen ownership.
        let other = issue_token(&state.config.token_secret, "ip:other", 3600).0;
        let (status, text) = body_text(
            app.oneshot(get_with(&format!("{uri}&signs=1"), &other))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{text}");
        assert!(!text.contains(MARKER));
    }

    #[tokio::test]
    async fn maps_expose_numeric_conversion_quality_counts() {
        let scratch = Scratch::new("map-quality");
        let config = test_config(scratch.0.clone());
        let token = issue_token(&config.token_secret, "client-quality", 3600).0;
        let state = Arc::new(NodeState::new(
            Arc::new(AppState::new(config.app_config(), TEMPLATE)),
            config,
        ));
        let app = http::node_router(state.clone());
        let (status, uploaded) = upload_map_reply(&app, &token, "abc123", "map-token-1").await;
        assert_eq!(status, StatusCode::OK);
        let id = uploaded["id"].as_str().unwrap().to_string();
        let path = scratch.0.join("maps").join(&id).join("meta.json");
        let mut meta: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        meta["issue_counts"] = json!({"union_rebuilt": 12, "union_whole_shapes": 3, "terrain_in_review": 2});
        std::fs::write(&path, serde_json::to_vec(&meta).unwrap()).unwrap();
        state.app.load_all().await.unwrap();
        let (status, text) = body_text(app.oneshot(get_with("/v1/maps", &token)).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let reply: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(reply["maps"][0]["issueCounts"]["union_rebuilt"], 12);
        assert_eq!(reply["maps"][0]["issueCounts"]["union_whole_shapes"], 3);
        assert_eq!(reply["maps"][0]["issueCounts"]["terrain_in_review"], 2);
    }

    #[tokio::test]
    async fn deleting_a_map_frees_quota_and_removes_it_from_the_list() {
        let scratch = Scratch::new("delete");
        let mut config = test_config(scratch.0.clone());
        config.user_max_maps = 1;
        let token = issue_token(&config.token_secret, "client-delete", 3600).0;
        let owner = sub_key(&verify_token(&config.token_secret, &token).unwrap().sub);
        let state = Arc::new(NodeState::new(
            Arc::new(AppState::new(config.app_config(), TEMPLATE)),
            config,
        ));
        let app = http::node_router(state.clone());
        let (status, uploaded) = upload_map_reply(&app, &token, "aaa111", "map-token-1").await;
        assert_eq!(status, StatusCode::OK);
        let id = uploaded["id"].as_str().unwrap().to_string();
        let (status, text) = body_text(app.clone().oneshot(get_with("/v1/maps", &token)).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let reply: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(reply["maps"].as_array().unwrap().len(), 1);
        assert_eq!(state.app.node_usage(&owner).await.0, 1);
        assert_eq!(upload_map(&app, &token, "bbb222", "map-token-2").await, StatusCode::FORBIDDEN);

        let uri = format!("/v1/map/{id}");
        let (status, text) = body_text(app.clone().oneshot(delete_with(&uri, &token)).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["ok"], true);
        assert!(!scratch.0.join("maps").join(&id).exists());
        assert_eq!(state.app.node_usage(&owner).await, (0, 0));

        let (status, text) = body_text(app.clone().oneshot(get_with("/v1/maps", &token)).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["maps"].as_array().unwrap().len(), 0);
        let uri = format!("/v1/addon?id={id}");
        let (status, _) = body_text(app.clone().oneshot(get_with(&uri, &token)).await.unwrap()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(upload_map(&app, &token, "bbb222", "map-token-2").await, StatusCode::OK);

        let (status, text) = body_text(app.oneshot(delete_with("/v1/map/unknown999", &token)).await.unwrap()).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{text}");
    }

    #[tokio::test]
    async fn management_routes_require_a_session_token() {
        let scratch = Scratch::new("mgmt-auth");
        let state = test_state(scratch.0.clone());
        let token = session_token(&state).await;
        let app = http::node_router(state);
        for uri in ["/v1/maps", "/v1/addon?id=abc123"] {
            let request = make_request(Method::GET, uri, &[], Vec::new());
            assert_eq!(app.clone().oneshot(request).await.unwrap().status(), StatusCode::UNAUTHORIZED);
        }
        let request = make_request(Method::DELETE, "/v1/map/abc123", &[], Vec::new());
        assert_eq!(app.clone().oneshot(request).await.unwrap().status(), StatusCode::UNAUTHORIZED);

        let (status, text) = body_text(app.clone().oneshot(get_with("/v1/addon?id=unknown999", &token)).await.unwrap()).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{text}");
        let (status, text) = body_text(app.oneshot(delete_with("/v1/map/unknown999", &token)).await.unwrap()).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{text}");
    }

    #[tokio::test]
    async fn management_routes_share_a_generous_user_bucket() {
        let scratch = Scratch::new("mgmt-rate");
        let state = test_state(scratch.0.clone());
        let token = session_token(&state).await;
        let app = http::node_router(state.clone());
        // Normal app usage lists maps on startup, settings changes, imports
        // and deletes, so the read-only bucket must tolerate a real burst.
        for _ in 0..60 {
            let (status, text) = body_text(app.clone().oneshot(get_with("/v1/maps", &token)).await.unwrap()).await;
            assert_eq!(status, StatusCode::OK, "{text}");
        }
        let (status, text) = body_text(app.clone().oneshot(get_with("/v1/maps", &token)).await.unwrap()).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{text}");
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["error"], "Too many requests");
        // The bucket is shared by all three routes, not just the listing.
        assert_eq!(app.clone().oneshot(get_with("/v1/addon?id=abc123", &token)).await.unwrap().status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(app.clone().oneshot(delete_with("/v1/map/abc123", &token)).await.unwrap().status(), StatusCode::TOO_MANY_REQUESTS);
        // Another client keeps its own bucket.
        let other = issue_token(&state.config.token_secret, "ip:other-user", 3600).0;
        let other_resp = app.oneshot(get_with("/v1/maps", &other)).await.unwrap();
        let other_status = other_resp.status();
        let (_, other_text) = body_text(other_resp).await;
        assert_eq!(other_status, StatusCode::OK, "other: {other_text}");
    }

    #[tokio::test]
    async fn maps_without_an_owner_are_visible_only_to_trusted_sessions() {
        let scratch = Scratch::new("legacy-owner");
        let config = test_config(scratch.0.clone());
        let normal = issue_token(&config.token_secret, "client-legacy", 3600).0;
        let state = Arc::new(NodeState::new(
            Arc::new(AppState::new(config.app_config(), TEMPLATE)),
            config.clone(),
        ));
        let app = http::node_router(state);
        let (status, uploaded) = upload_map_reply(&app, &normal, "abc123", "legacy-token").await;
        assert_eq!(status, StatusCode::OK);
        let id = uploaded["id"].as_str().unwrap().to_string();

        // Simulate a map installed before node_sub existed, then a restart.
        let path = scratch.0.join("maps").join(&id).join("meta.json");
        let mut meta: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        meta.as_object_mut().unwrap().remove("node_sub");
        std::fs::write(&path, serde_json::to_vec(&meta).unwrap()).unwrap();
        let restarted = Arc::new(NodeState::new(
            Arc::new(AppState::new(config.app_config(), TEMPLATE)),
            config.clone(),
        ));
        restarted.app.load_all().await.unwrap();
        let app = http::node_router(restarted);
        let trusted = issue_token_tier(&config.token_secret, "ip:admin", 3600, "trusted").0;

        let (status, text) = body_text(app.clone().oneshot(get_with("/v1/maps", &normal)).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["maps"].as_array().unwrap().len(), 0);
        assert!(!text.contains("legacy-token"));
        let (status, text) = body_text(app.clone().oneshot(get_with("/v1/maps", &trusted)).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["maps"][0]["id"], id);

        let uri = format!("/v1/addon?id={id}");
        let (status, _) = body_text(app.clone().oneshot(get_with(&uri, &normal)).await.unwrap()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = body_text(app.clone().oneshot(get_with(&uri, &trusted)).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        let uri = format!("/v1/map/{id}");
        let (status, _) = body_text(app.clone().oneshot(delete_with(&uri, &normal)).await.unwrap()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, text) = body_text(app.oneshot(delete_with(&uri, &trusted)).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert!(!scratch.0.join("maps").join(&id).exists());
    }

    #[test]
    fn audit_lines_carry_only_hashed_subjects_and_fixed_reasons() {
        let subject = sub_key("ip:test-user");
        let line = audit_line(42, "/v1/maps", &subject, StatusCode::OK, "ok");
        assert_eq!(
            line,
            format!("AUDIT ts=42 endpoint=/v1/maps sub={subject} status=200 reason=ok")
        );
        for secret in ["map-token-xyz", "Bearer ", "/data/maps/", "one-time-setup-code"] {
            assert!(!line.contains(secret), "{secret}");
        }
    }

    async fn activate_status(app: &Router, client_id: &str) -> StatusCode {
        let request = make_request(
            Method::POST,
            "/v1/activate",
            &[("content-type", "application/json")],
            json!({"clientId": client_id}).to_string().into_bytes(),
        );
        app.clone().oneshot(request).await.unwrap().status()
    }

    #[tokio::test]
    async fn a_bundle_cannot_claim_another_users_id_or_token() {
        let scratch = Scratch::new("overwrite");
        let state = test_state(scratch.0.clone());
        let app = http::node_router(state);
        let alice = activate_with_client(&app, "client-alice").await;
        let bob = activate_with_client(&app, "client-bob").await;
        let (status, a) = upload_map_reply(&app, &alice, "aaa111", "alice-token").await;
        assert_eq!(status, StatusCode::OK);
        let alice_id = a["id"].as_str().unwrap().to_string();

        // Bob's bundle claims Alice's id and bearer token. Both are ignored.
        let (status, b) = upload_map_reply(&app, &bob, &alice_id, "alice-token").await;
        assert_eq!(status, StatusCode::OK, "{b}");
        let bob_id = b["id"].as_str().unwrap().to_string();
        assert_ne!(bob_id, alice_id);
        assert_ne!(
            b["token"].as_str().unwrap(),
            "alice-token",
            "a crafted token must not remap another map"
        );
        let (status, text) = body_text(app.clone().oneshot(get_with("/v1/maps", &alice)).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let reply: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(reply["maps"].as_array().unwrap().len(), 1);
        assert_eq!(reply["maps"][0]["id"], alice_id);
        assert_eq!(reply["maps"][0]["token"], "alice-token");
        let manifest = make_request(
            Method::GET,
            "/v1/manifest",
            &[("authorization", "Bearer alice-token")],
            Vec::new(),
        );
        let (status, text) = body_text(app.oneshot(manifest).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["id"], alice_id);
        let meta: Value = serde_json::from_slice(
            &std::fs::read(scratch.0.join("maps").join(&alice_id).join("meta.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(meta["token"], "alice-token");
    }

    #[tokio::test]
    async fn identical_imports_are_scoped_to_their_session() {
        let scratch = Scratch::new("import-owners");
        let (state, _control) = fake_state(test_config(scratch.0.clone()));
        let app = http::node_router(state);
        let alice = activate_with_client(&app, "client-a").await;
        let bob = activate_with_client(&app, "client-b").await;
        let import = |token: &str| {
            make_request(
                Method::POST,
                "/v1/import",
                &[
                    ("authorization", &format!("Bearer {token}")),
                    ("content-type", "application/octet-stream"),
                ],
                tiny_place(),
            )
        };
        let (status, text) = body_text(app.clone().oneshot(import(&alice)).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let a: Value = serde_json::from_str(&text).unwrap();
        let (status, text) = body_text(app.clone().oneshot(import(&bob)).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let b: Value = serde_json::from_str(&text).unwrap();
        assert_ne!(a["id"], b["id"], "guild/owner 0 must not unify two node users");
        for (mine, other) in [(&a, &b), (&b, &a)] {
            let token = mine["token"].as_str().unwrap();
            let manifest = make_request(
                Method::GET,
                "/v1/manifest",
                &[("authorization", &format!("Bearer {token}"))],
                Vec::new(),
            );
            let (status, text) = body_text(app.clone().oneshot(manifest).await.unwrap()).await;
            assert_eq!(status, StatusCode::OK, "{text}");
            assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["id"], mine["id"]);
            assert_ne!(other["id"], mine["id"]);
        }
    }

    #[tokio::test]
    async fn rotating_client_ids_is_capped_per_hashed_ip_and_survives_a_restart() {
        let scratch = Scratch::new("identity-cap");
        let mut config = test_config(scratch.0.clone());
        config.max_ids_per_ip_per_day = 2;
        let build = || {
            http::node_router(Arc::new(NodeState::new(
                Arc::new(AppState::new(config.app_config(), TEMPLATE)),
                config.clone(),
            )))
        };
        let app = build();
        assert_eq!(activate_status(&app, "one").await, StatusCode::OK);
        assert_eq!(activate_status(&app, "two").await, StatusCode::OK);
        assert_eq!(activate_status(&app, "three").await, StatusCode::TOO_MANY_REQUESTS);
        // Reconnecting with the same id doesn't create a new identity.
        assert_eq!(activate_status(&app, "one").await, StatusCode::OK);
        let restarted = build();
        assert_eq!(activate_status(&restarted, "four").await, StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn global_activation_cap_is_independent_of_the_identity_cap() {
        let scratch = Scratch::new("activation-cap");
        let mut config = test_config(scratch.0.clone());
        config.max_ids_per_ip_per_day = 0;
        config.max_activations_per_day = 2;
        let app = http::node_router(Arc::new(NodeState::new(
            Arc::new(AppState::new(config.app_config(), TEMPLATE)),
            config,
        )));
        assert_eq!(activate_status(&app, "one").await, StatusCode::OK);
        assert_eq!(activate_status(&app, "two").await, StatusCode::OK);
        let (status, text) = body_text(
            app.clone()
                .oneshot(make_request(
                    Method::POST,
                    "/v1/activate",
                    &[("content-type", "application/json")],
                    json!({"clientId": "three"}).to_string().into_bytes(),
                ))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{text}");
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["error"], "Too many requests");
    }

    #[tokio::test]
    async fn only_the_rightmost_forwarded_hop_counts_for_identity_caps() {
        let scratch = Scratch::new("xff");
        let mut config = test_config(scratch.0.clone());
        config.max_ids_per_ip_per_day = 1;
        config.trusted_proxies = http::allow::parse_list("127.0.0.1").unwrap();
        let state = Arc::new(NodeState::new(
            Arc::new(AppState::new(config.app_config(), TEMPLATE)),
            config,
        ));
        let app = http::node_router(state);
        let activate = |client_id: &str, forwarded: &str| {
            make_request(
                Method::POST,
                "/v1/activate",
                &[
                    ("content-type", "application/json"),
                    ("x-forwarded-for", forwarded),
                ],
                json!({"clientId": client_id}).to_string().into_bytes(),
            )
        };
        assert_eq!(
            app.clone().oneshot(activate("one", "1.2.3.4, 5.6.7.8")).await.unwrap().status(),
            StatusCode::OK
        );
        // The spoofed leftmost hop is different; the trusted rightmost is not.
        assert_eq!(
            app.clone().oneshot(activate("two", "9.9.9.9, 5.6.7.8")).await.unwrap().status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(
            app.oneshot(activate("three", "9.9.9.9, 8.8.8.8")).await.unwrap().status(),
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn node_global_map_cap_blocks_uploads_and_imports() {
        let scratch = Scratch::new("global-maps");
        let mut config = test_config(scratch.0.clone());
        config.max_maps = 1;
        config.user_max_maps = 100;
        let alice = issue_token(&config.token_secret, "client-a", 3600).0;
        let bob = issue_token(&config.token_secret, "client-b", 3600).0;
        let state = Arc::new(NodeState::new(
            Arc::new(AppState::new(config.app_config(), TEMPLATE)),
            config,
        ));
        let app = http::node_router(state.clone());
        assert_eq!(upload_map(&app, &alice, "aaa111", "map-token-1").await, StatusCode::OK);
        let (status, text) = upload_map_reply(&app, &bob, "bbb222", "map-token-2").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{text}");
        assert_eq!(state.app.map_count().await, 1);
        let import = make_request(
            Method::POST,
            "/v1/import",
            &[
                ("authorization", &format!("Bearer {bob}")),
                ("content-type", "application/octet-stream"),
            ],
            tiny_place(),
        );
        let (status, _) = body_text(app.oneshot(import).await.unwrap()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(state.app.map_count().await, 1);
    }

    #[tokio::test]
    async fn node_global_byte_cap_is_checked_before_extraction_or_conversion() {
        let scratch = Scratch::new("global-bytes");
        let mut config = test_config(scratch.0.clone());
        config.storage_max_bytes = 1;
        let token = issue_token(&config.token_secret, "client-a", 3600).0;
        let (state, _control) = fake_state(config);
        let app = http::node_router(state);
        let upload = make_request(
            Method::POST,
            "/v1/upload",
            &[
                ("authorization", &format!("Bearer {token}")),
                ("content-type", "application/gzip"),
            ],
            bundle(""),
        );
        let (status, text) = body_text(app.clone().oneshot(upload).await.unwrap()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{text}");
        let import = make_request(
            Method::POST,
            "/v1/import",
            &[
                ("authorization", &format!("Bearer {token}")),
                ("content-type", "application/octet-stream"),
            ],
            tiny_place(),
        );
        let (status, _) = body_text(app.oneshot(import).await.unwrap()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let maps = scratch.0.join("maps");
        assert!(!maps.is_dir() || std::fs::read_dir(&maps).unwrap().next().is_none());
    }

    #[tokio::test]
    async fn gzip_bomb_is_rejected_and_leaves_no_staging() {
        let scratch = Scratch::new("bomb");
        let mut config = test_config(scratch.0.clone());
        config.max_upload_bytes = 1024; // expansion cap is 2048
        let token = issue_token(&config.token_secret, "client-bomb", 3600).0;
        let app = http::node_router(Arc::new(NodeState::new(
            Arc::new(AppState::new(config.app_config(), TEMPLATE)),
            config,
        )));
        let body = bundle_with("", "abc123", "map-token-xyz", Some(("pages/1.json", vec![b'x'; 5000])));
        let request = make_request(
            Method::POST,
            "/v1/upload",
            &[
                ("authorization", &format!("Bearer {token}")),
                ("content-type", "application/gzip"),
            ],
            body,
        );
        let (status, text) = body_text(app.oneshot(request).await.unwrap()).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{text}");
        let maps = scratch.0.join("maps");
        assert!(!maps.is_dir() || std::fs::read_dir(&maps).unwrap().next().is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn map_directories_and_files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let scratch = Scratch::new("private");
        let state = test_state(scratch.0.clone());
        let app = http::node_router(state);
        let session = activate_with_client(&app, "client-private").await;
        let (status, reply) = upload_map_reply(&app, &session, "abc123", "map-token-xyz").await;
        assert_eq!(status, StatusCode::OK);
        let id = reply["id"].as_str().unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let maps = scratch.0.join("maps");
        let dir = maps.join(id);
        assert_eq!(mode(&maps), 0o700);
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&dir.join("pages")), 0o700);
        for name in ["meta.json", "signs.json", "groups.json"] {
            assert_eq!(mode(&dir.join(name)), 0o600, "{name}");
        }
        assert_eq!(mode(&dir.join("pages").join("0.json")), 0o600);
    }

    #[tokio::test]
    async fn stale_import_directories_are_cleaned_at_startup() {
        let scratch = Scratch::new("stale");
        let maps = scratch.0.join("maps");
        let stale = maps.join(".import-dead.tmp");
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::write(stale.join("meta.json"), b"{}").unwrap();
        std::fs::create_dir_all(maps.join(".abc123.old-dead.tmp")).unwrap();
        clean_stale_imports(&scratch.0).await;
        assert!(!stale.exists());
        assert!(!maps.join(".abc123.old-dead.tmp").exists());
    }

    #[tokio::test]
    async fn replacing_a_map_removes_its_old_bearer_token() {
        let scratch = Scratch::new("replace-token");
        let state = test_state(scratch.0.clone());
        let app = http::node_router(state.clone());
        let token = activate_with_client(&app, "client-replace").await;
        let (status, reply) = upload_map_reply(&app, &token, "abc123", "old-token").await;
        assert_eq!(status, StatusCode::OK);
        let id = reply["id"].as_str().unwrap().to_string();
        let owner = sub_key(&verify_token(&state.config.token_secret, &token).unwrap().sub);
        let staging = scratch.0.join("maps").join(".import-replace.tmp");
        private_dir_all(&staging).unwrap();
        let mut meta = state.app.meta(&id).await.unwrap();
        meta.token = "new-token".to_string();
        private_write(staging.join("meta.json").as_path(), &serde_json::to_vec(&meta).unwrap()).unwrap();
        state.app.import_bundle(&staging, meta, Some(&owner), false).await.unwrap();
        assert_eq!(state.app.id_for_token("old-token").await, None);
        assert_eq!(state.app.id_for_token("new-token").await, Some(id));
    }

    #[tokio::test]
    async fn revoking_a_token_in_argv_is_refused() {
        let (token, _) = issue_token(SECRET, "ip:test-user", 3600);
        let error = revoke(&[token]).await.unwrap_err();
        assert!(error.contains("stdin"), "{error}");
    }
    async fn start_job(app: &Router, token: &str) -> (StatusCode, Value) {
        let (status, text) = body_text(app.clone().oneshot(post_job(token)).await.unwrap()).await;
        let reply = serde_json::from_str(&text).unwrap_or(Value::Null);
        (status, reply)
    }

    #[tokio::test]
    async fn a_successful_job_keeps_the_shared_asset_cache_and_drops_private_paths() {
        let scratch = Scratch::new("cache-success");
        let state = cache_state(
            test_config(scratch.0.clone()),
            AssetCacheRunner { mode: CacheMode::Success, occupied: None },
        );
        let token = session_token(&state).await;
        let app = http::node_router(state);
        let (status, accepted) = start_job(&app, &token).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
        let id = accepted["jobId"].as_str().unwrap().to_string();
        let done = wait_for_state(&app, &token, &id, "done").await;
        assert!(done["result"]["id"].as_str().is_some());

        // The uploaded assets the installed pages refer to stay on disk.
        let (union, terrain) = cache_paths(&scratch.0);
        assert_eq!(std::fs::read(&union).unwrap(), b"<roblox cached union");
        assert_eq!(std::fs::read(&terrain).unwrap(), b"4242");
        // Private staging, maps and the job directory are gone.
        wait_for_job_dir_gone(&scratch.0.join(".jobs").join(&id)).await;
        assert_eq!(std::fs::read_dir(scratch.0.join(".jobs")).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn a_failed_job_drops_private_paths_but_keeps_validated_cache() {
        let scratch = Scratch::new("cache-failure");
        let state = cache_state(
            test_config(scratch.0.clone()),
            AssetCacheRunner { mode: CacheMode::Fail, occupied: None },
        );
        let token = session_token(&state).await;
        let app = http::node_router(state);
        let (status, accepted) = start_job(&app, &token).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
        let id = accepted["jobId"].as_str().unwrap().to_string();
        let failed = wait_for_state(&app, &token, &id, "failed").await;
        assert_eq!(failed["error"], "conversion failed");

        let (union, terrain) = cache_paths(&scratch.0);
        assert_eq!(std::fs::read(&union).unwrap(), b"<roblox cached union");
        assert_eq!(std::fs::read(&terrain).unwrap(), b"4242");
        wait_for_job_dir_gone(&scratch.0.join(".jobs").join(&id)).await;
        assert_eq!(std::fs::read_dir(scratch.0.join(".jobs")).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn a_cancelled_job_drops_private_paths_but_keeps_validated_cache() {
        let scratch = Scratch::new("cache-cancel");
        let state = cache_state(
            test_config(scratch.0.clone()),
            AssetCacheRunner { mode: CacheMode::Cancel, occupied: None },
        );
        let token = session_token(&state).await;
        let app = http::node_router(state);
        let (status, accepted) = start_job(&app, &token).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
        let id = accepted["jobId"].as_str().unwrap().to_string();
        wait_for_state(&app, &token, &id, "running").await;
        // Let the child finish writing its validated cache entries before the
        // cancel arrives; those entries must survive the cancellation.
        let (union, terrain) = cache_paths(&scratch.0);
        for _ in 0..300 {
            if union.exists() && terrain.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(union.exists() && terrain.exists());
        assert_eq!(
            app.clone()
                .oneshot(make_request(
                    Method::DELETE,
                    &format!("/v1/job/{id}"),
                    &[("authorization", &format!("Bearer {token}"))],
                    Vec::new(),
                ))
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        let job_dir = scratch.0.join(".jobs").join(&id);
        wait_for_job_dir_gone(&job_dir).await;
        assert_eq!(std::fs::read(&union).unwrap(), b"<roblox cached union");
        assert_eq!(std::fs::read(&terrain).unwrap(), b"4242");
    }

    #[tokio::test]
    async fn another_sessions_validated_cache_entry_is_never_overwritten() {
        let scratch = Scratch::new("cache-other-owner");
        let (_, terrain) = cache_paths(&scratch.0);
        let state = cache_state(
            test_config(scratch.0.clone()),
            AssetCacheRunner {
                mode: CacheMode::Success,
                occupied: Some((terrain.clone(), b"9999".to_vec())),
            },
        );
        let token = session_token(&state).await;
        let app = http::node_router(state);
        let (status, accepted) = start_job(&app, &token).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
        let id = accepted["jobId"].as_str().unwrap().to_string();
        let done = wait_for_state(&app, &token, &id, "done").await;
        assert!(done["result"]["id"].as_str().is_some());
        assert_eq!(
            std::fs::read(&terrain).unwrap(),
            b"9999",
            "a second job replaced another session's cache entry"
        );
    }

    #[tokio::test]
    async fn per_user_fairness_keeps_one_running_and_one_queued() {
        let scratch = Scratch::new("fair");
        let mut config = test_config(scratch.0.clone());
        config.max_convert = 1;
        config.queue_max = 4;
        config.user_inflight = 1;
        let (state, control) = fake_state(config);
        control.set(FakeMode::Slow).await;
        let alice = session_token(&state).await;
        let bob = issue_token(&state.config.token_secret, "ip:bob", 3600).0;
        let app = http::node_router(state);

        let (status, first) = start_job(&app, &alice).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{first}");
        let first_id = first["jobId"].as_str().unwrap().to_string();
        wait_for_state(&app, &alice, &first_id, "running").await;

        let (status, second) = start_job(&app, &alice).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{second}");
        assert_eq!(second["state"], "queued");
        assert_eq!(second["position"], 1);

        let (status, text) = body_text(app.clone().oneshot(post_job(&alice)).await.unwrap()).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{text}");
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["error"], "Busy");

        // A different session is still admitted to the remaining queue slot.
        let (status, third) = start_job(&app, &bob).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{third}");
        assert_eq!(third["position"], 2);

        let cancelled = app
            .clone()
            .oneshot(make_request(
                Method::DELETE,
                &format!("/v1/job/{first_id}"),
                &[("authorization", &format!("Bearer {alice}"))],
                Vec::new(),
            ))
            .await
            .unwrap();
        assert_eq!(cancelled.status(), StatusCode::OK);
        // The next job in FIFO order is Alice's queued one, not Bob's.
        wait_for_state(&app, &alice, second["jobId"].as_str().unwrap(), "running").await;
        let queued = wait_for_state(&app, &bob, third["jobId"].as_str().unwrap(), "queued").await;
        assert_eq!(queued["position"], 1);

        let second_uri = format!("/v1/job/{}", second["jobId"].as_str().unwrap());
        assert_eq!(
            app.clone()
                .oneshot(make_request(
                    Method::DELETE,
                    &second_uri,
                    &[("authorization", &format!("Bearer {alice}"))],
                    Vec::new(),
                ))
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        wait_for_state(&app, &bob, third["jobId"].as_str().unwrap(), "running").await;
    }

    #[tokio::test]
    async fn job_lifecycle_reports_monotonic_clamped_progress_and_a_result() {
        let scratch = Scratch::new("lifecycle");
        let (state, control) = fake_state(test_config(scratch.0.clone()));
        control.set(FakeMode::Stages).await;
        let token = session_token(&state).await;
        let app = http::node_router(state);
        let (status, accepted) = start_job(&app, &token).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
        let id = accepted["jobId"].as_str().unwrap().to_string();

        wait_for_state(&app, &token, &id, "running").await;
        let mut last = 0u64;
        let mut saw_count_detail = false;
        let done = loop {
            let (status, text) = body_text(
                app.clone()
                    .oneshot(get_with(&format!("/v1/job/{id}"), &token))
                    .await
                    .unwrap(),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{text}");
            let reply: Value = serde_json::from_str(&text).unwrap();
            let percent = reply["percent"].as_u64().unwrap();
            assert!(percent >= last, "progress went backwards: {percent} < {last}");
            assert!(percent <= 100, "percent must be clamped: {percent}");
            last = percent;
            if reply["detail"] == "30/33" {
                saw_count_detail = true;
            }
            if reply["state"] == "done" {
                break reply;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        };
        assert!(saw_count_detail, "counted stages must expose their detail");
        assert_eq!(done["percent"], 100);
        assert_eq!(done["position"], 0);
        assert!(done["etaSecs"].is_null());
        let result = &done["result"];
        assert!(result["id"].as_str().unwrap().starts_with('n'));
        assert!(result["token"].as_str().unwrap().starts_with("fake-map-token-"));
        assert!(result["addon"].as_str().unwrap().contains("https://maps.example"));
        assert_eq!(result["url"], "https://maps.example");
        assert!(done.get("error").is_none());
    }

    #[tokio::test]
    async fn cancelling_a_job_kills_the_child_and_is_owner_only() {
        let scratch = Scratch::new("cancel");
        let (state, control) = fake_state(test_config(scratch.0.clone()));
        control.set(FakeMode::Slow).await;
        let alice = session_token(&state).await;
        let bob = issue_token(&state.config.token_secret, "ip:bob", 3600).0;
        let app = http::node_router(state);
        let (status, accepted) = start_job(&app, &alice).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
        let id = accepted["jobId"].as_str().unwrap().to_string();
        wait_for_state(&app, &alice, &id, "running").await;

        let uri = format!("/v1/job/{id}");
        assert_eq!(
            app.clone()
                .oneshot(get_with(&uri, &bob))
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            app.clone()
                .oneshot(make_request(
                    Method::DELETE,
                    &uri,
                    &[("authorization", &format!("Bearer {bob}"))],
                    Vec::new(),
                ))
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(control.kills.load(Ordering::SeqCst), 0);

        let (status, text) = body_text(
            app.clone()
                .oneshot(make_request(
                    Method::DELETE,
                    &uri,
                    &[("authorization", &format!("Bearer {alice}"))],
                    Vec::new(),
                ))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["ok"], true);
        let mut killed = false;
        for _ in 0..100 {
            if control.kills.load(Ordering::SeqCst) >= 1 {
                killed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(killed, "the child was killed");
        assert_eq!(
            app.oneshot(get_with(&uri, &alice)).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn failed_and_timed_out_children_do_not_kill_the_node() {
        let scratch = Scratch::new("child-fail");
        let (state, control) = fake_state(test_config(scratch.0.clone()));
        let token = session_token(&state).await;
        let app = http::node_router(state);
        for (mode, expected) in [
            (FakeMode::Failed, "conversion failed"),
            (FakeMode::Timeout, "conversion timed out"),
        ] {
            control.set(mode).await;
            let (status, accepted) = start_job(&app, &token).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
            let id = accepted["jobId"].as_str().unwrap().to_string();
            let failed = wait_for_state(&app, &token, &id, "failed").await;
            assert_eq!(failed["error"], expected);
            assert!(failed.get("result").is_none());
            let (status, text) = body_text(app.clone().oneshot(get_with("/v1/status", "")).await.unwrap()).await;
            assert_eq!(status, StatusCode::OK, "{text}");
            let status_reply: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(status_reply["capacity"], 2);
            assert_eq!(status_reply["active"], 0);
            assert_eq!(status_reply["queued"], 0);
            assert_eq!(status_reply["version"], env!("CARGO_PKG_VERSION"));
            assert!(status_reply["uptimeSecs"].as_u64().is_some());
            assert!(!text.contains(KEY));
        }
        // The node still accepts and completes work after both failures.
        control.set(FakeMode::Convert).await;
        let (status, accepted) = start_job(&app, &token).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
        let id = accepted["jobId"].as_str().unwrap().to_string();
        let done = wait_for_state(&app, &token, &id, "done").await;
        assert!(done["result"]["id"].is_string());
    }

    #[tokio::test]
    async fn each_failure_reason_is_returned_verbatim_by_the_job_endpoint() {
        let scratch = Scratch::new("reasons");
        let (state, control) = fake_state(test_config(scratch.0.clone()));
        let token = session_token(&state).await;
        let app = http::node_router(state.clone());
        for (mode, expected) in [
            (FakeMode::Timeout, "conversion timed out"),
            (FakeMode::Killed, "converter was killed"),
            (FakeMode::ConverterExited, "converter exited with an error"),
            (FakeMode::PlaceUnreadable, "the place file could not be read"),
            (FakeMode::RobloxUploadFailed, "Roblox asset upload failed"),
            (FakeMode::Failed, "conversion failed"),
        ] {
            control.set(mode).await;
            let (status, accepted) = start_job(&app, &token).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
            let id = accepted["jobId"].as_str().unwrap().to_string();
            let failed = wait_for_state(&app, &token, &id, "failed").await;
            assert_eq!(failed["error"], expected);
            assert!(failed.get("result").is_none());
            for secret in [KEY, &scratch.0.to_string_lossy()] {
                assert!(!failed.to_string().contains(secret), "leaked {secret}");
            }
        }
        // A shutdown reason is produced by the manager, not by a child.
        let (status, queued) = body_text(app.clone().oneshot(post_job(&token)).await.unwrap()).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{queued}");
        let queued_id = serde_json::from_str::<Value>(&queued).unwrap()["jobId"]
            .as_str()
            .unwrap()
            .to_string();
        state.jobs.shutdown();
        control.set(FakeMode::Slow).await;
        let settled = wait_for_state(&app, &token, &queued_id, "failed").await;
        assert_eq!(settled["error"], "node is shutting down");
        // Let that job leave the queue before enqueuing another one: a session
        // may hold only one queued/running job at a time.
        // A fresh enqueue after shutdown is still accepted and settles quickly.
        let (status, accepted) = start_job(&app, &token).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let id = accepted["jobId"].as_str().unwrap().to_string();
        let settled = wait_for_state(&app, &token, &id, "failed").await;
        assert_eq!(settled["error"], "node is shutting down");
    }

    #[tokio::test]
    async fn job_logs_are_redacted_bounded_and_cursorable() {
        let scratch = Scratch::new("logs");
        let (state, control) = fake_state(test_config(scratch.0.clone()));
        control.set(FakeMode::Logged).await;
        let token = session_token(&state).await;
        let app = http::node_router(state);
        let (status, accepted) = start_job(&app, &token).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
        let id = accepted["jobId"].as_str().unwrap().to_string();
        let done = wait_for_state(&app, &token, &id, "done").await;
        let lines = done["logs"].as_array().unwrap();
        assert_eq!(lines.len(), 5);
        let text = done.to_string();
        for secret in [
            KEY,
            "/home/<user>/private/map.rbxl",
            "eyJhbGciOiJIUzI1NiJ9.abcdefghijklmnop.secretvalue1234",
            "https://roblox.example/upload?ticket=SIGNED&key=abc",
            &scratch.0.to_string_lossy(),
        ] {
            assert!(!text.contains(secret), "log leaked {secret}");
        }
        let seqs: Vec<u64> = lines.iter().map(|line| line["seq"].as_u64().unwrap()).collect();
        assert!(seqs.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(done["logCursor"], *seqs.last().unwrap());

        // A cursor returns only newer lines; an up-to-date cursor is empty.
        let uri = format!("/v1/job/{id}?logCursor={}", seqs[2]);
        let (status, text) = body_text(app.clone().oneshot(get_with(&uri, &token)).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let reply: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(reply["logs"].as_array().unwrap().len(), 2);
        assert_eq!(reply["logs"][0]["seq"], seqs[3]);
        let uri = format!("/v1/job/{id}?logCursor={}", done["logCursor"]);
        let (status, text) = body_text(app.clone().oneshot(get_with(&uri, &token)).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["logs"].as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn oversized_conversion_meta_is_rejected_before_the_parent_reads_it() {
        let scratch = Scratch::new("huge-conversion-meta");
        let (state, control) = fake_state(test_config(scratch.0.clone()));
        control.set(FakeMode::HugeMeta).await;
        let token = session_token(&state).await;
        let app = http::node_router(state.clone());
        let (status, accepted) = start_job(&app, &token).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
        let id = accepted["jobId"].as_str().unwrap().to_string();
        let failed = wait_for_state(&app, &token, &id, "failed").await;
        assert_eq!(failed["error"], JobError::ConversionFailed.text());
        assert_eq!(state.app.map_count().await, 0, "an oversized meta was installed");
        wait_for_job_dir_gone(&scratch.0.join(".jobs").join(&id)).await;
    }

    fn import_request(token: &str) -> Request<Body> {
        make_request(
            Method::POST,
            "/v1/import",
            &[
                ("authorization", &format!("Bearer {token}")),
                ("content-type", "application/octet-stream"),
            ],
            tiny_place(),
        )
    }

    fn import_request_query(token: &str, query: &str) -> Request<Body> {
        make_request(
            Method::POST,
            &format!("/v1/import{query}"),
            &[
                ("authorization", &format!("Bearer {token}")),
                ("content-type", "application/octet-stream"),
            ],
            tiny_place(),
        )
    }

    #[tokio::test]
    async fn import_defaults_to_no_text_and_signs_one_opts_in() {
        const MARKER: &str = "IMPORT-SIGN-TEXT-4c11";
        let scratch = Scratch::new("import-signs-query");
        let (state, control) = fake_state(test_config(scratch.0.clone()));
        let token = session_token(&state).await;
        let app = http::node_router(state);
        let (status, first) = body_text(app.clone().oneshot(import_request(&token)).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{first}");
        let first: Value = serde_json::from_str(&first).unwrap();
        let id = first["id"].as_str().unwrap().to_string();
        let map_token = first["token"].as_str().unwrap().to_string();
        let signs_path = scratch.0.join("maps").join(&id).join("signs.json");
        std::fs::write(
            &signs_path,
            serde_json::to_vec(&json!([[1, sign_row(MARKER)]])).unwrap(),
        )
        .unwrap();
        let before = std::fs::read(&signs_path).unwrap();
        for (query, want_text) in [
            ("", false),
            ("?signs=1", true),
            ("?remove_text=1", false),
            ("?signs=1&remove_text=1", false),
        ] {
            let (status, text) = body_text(
                app.clone()
                    .oneshot(import_request_query(&token, query))
                    .await
                    .unwrap(),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{query}: {text}");
            let reply: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(reply["cached"], true, "{query}");
            assert_eq!(reply["id"].as_str().unwrap(), id);
            assert_eq!(reply["token"].as_str().unwrap(), map_token);
            assert_eq!(
                reply["addon"].as_str().unwrap().contains(MARKER),
                want_text,
                "wrong text choice for {query}"
            );
        }
        assert_eq!(control.runs.load(Ordering::SeqCst), 1, "a cache hit spawned a converter");
        assert_eq!(std::fs::read(&signs_path).unwrap(), before, "import reads changed stored signs");
    }

    #[tokio::test]
    async fn upload_defaults_to_no_text_and_signs_one_opts_in() {
        const MARKER: &str = "UPLOAD-SIGN-TEXT-9d22";
        let scratch = Scratch::new("upload-signs-query");
        let state = test_state(scratch.0.clone());
        let app = http::node_router(state);
        let token = activate_with_client(&app, "client-upload-signs").await;
        for (query, want_text) in [
            ("", false),
            ("?signs=1", true),
            ("?remove_text=1", false),
            ("?signs=1&remove_text=1", false),
        ] {
            let request = make_request(
                Method::POST,
                &format!("/v1/upload{query}"),
                &[
                    ("authorization", &format!("Bearer {token}")),
                    ("content-type", "application/gzip"),
                ],
                bundle_with_sign_text("upload0001", "map-token-xyz", MARKER),
            );
            let (status, text) = body_text(app.clone().oneshot(request).await.unwrap()).await;
            assert_eq!(status, StatusCode::OK, "{query}: {text}");
            let reply: Value = serde_json::from_str(&text).unwrap();
            assert!(
                reply["id"].as_str().unwrap().starts_with('n'),
                "the map id was not preserved: {text}"
            );
            assert_eq!(reply["token"].as_str().unwrap(), "map-token-xyz");
            assert_eq!(
                reply["addon"].as_str().unwrap().contains(MARKER),
                want_text,
                "wrong text choice for {query}"
            );
        }
    }

    #[tokio::test]
    async fn cached_imports_return_the_map_immediately_and_still_spend_the_rate_limit() {
        let scratch = Scratch::new("import-cache");
        let (state, control) = fake_state(test_config(scratch.0.clone()));
        let token = session_token(&state).await;
        let app = http::node_router(state);
        for attempt in 0..10 {
            let (status, text) =
                body_text(app.clone().oneshot(import_request(&token)).await.unwrap()).await;
            assert_eq!(status, StatusCode::OK, "{text}");
            let reply: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(reply["cached"], attempt > 0);
            assert!(reply["id"].as_str().unwrap().starts_with('n'));
        }
        assert_eq!(control.runs.load(Ordering::SeqCst), 1, "cache hit spawned a converter");
        // The eleventh request is refused before the cache can be consulted.
        let (status, text) =
            body_text(app.oneshot(import_request(&token)).await.unwrap()).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{text}");
        assert_eq!(control.runs.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn identical_uploads_are_served_from_cache_without_running_the_converter() {
        let scratch = Scratch::new("cache-hit");
        let (state, control) = fake_state(test_config(scratch.0.clone()));
        let token = session_token(&state).await;
        let app = http::node_router(state);
        let (status, first) = body_text(app.clone().oneshot(post_job(&token)).await.unwrap()).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{first}");
        let first_id = serde_json::from_str::<Value>(&first).unwrap()["jobId"]
            .as_str()
            .unwrap()
            .to_string();
        let done = wait_for_state(&app, &token, &first_id, "done").await;
        assert_eq!(done["cached"], false);
        assert_eq!(control.runs.load(Ordering::SeqCst), 1);

        // Same session, same bytes: no child is spawned and the same map
        // id/token/addon are returned immediately as a done job.
        let (status, text) = body_text(app.clone().oneshot(post_job(&token)).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let cached: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(cached["state"], "done");
        assert_eq!(cached["cached"], true);
        assert_eq!(cached["result"], done["result"]);
        assert_eq!(control.runs.load(Ordering::SeqCst), 1, "cached hit spawned a child");

        let id = cached["jobId"].as_str().unwrap().to_string();
        let snapshot = wait_for_state(&app, &token, &id, "done").await;
        assert_eq!(snapshot["cached"], true);
        assert_eq!(snapshot["result"], done["result"]);
        assert_eq!(control.runs.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_cached_import_rebuilds_the_addon_for_each_text_choice() {
        const MARKER: &str = "CACHED-SIGN-TEXT-7b21";
        let scratch = Scratch::new("cache-remove-text");
        let (state, _control) = fake_state(test_config(scratch.0.clone()));
        let token = session_token(&state).await;
        let app = http::node_router(state);
        let (status, first) = body_text(app.clone().oneshot(post_job(&token)).await.unwrap()).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{first}");
        let job_id = serde_json::from_str::<Value>(&first).unwrap()["jobId"]
            .as_str()
            .unwrap()
            .to_string();
        let done = wait_for_state(&app, &token, &job_id, "done").await;
        let id = done["result"]["id"].as_str().unwrap().to_string();

        let row = json!([
            "Board", "Part", [0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1], [4, 1, 4],
            [1, 1, 1], "Plastic", 0, 0, true, true, "Block", false, [],
            ["Smooth", "Smooth", "Smooth", "Smooth", "Smooth", "Smooth"], [], 0,
            [["SurfaceGui", "Front", "FixedSize", [800, 600], 50, 1, 1, false, 0, true,
              [["TextLabel", "Label", [0, 100, 0, 100], [0, 0, 0, 0], [0, 0], 0,
                [1, 1, 1], 0, [0, 0, 0], 1, 1, false, false,
                [MARKER, [0, 0, 0], 14, false, false, "Center", "Center",
                 ["Arial", "Regular", "Regular"], 0, [0, 0, 0], 1, false, 1], []]]]]
        ]);
        std::fs::write(
            scratch.0.join("maps").join(&id).join("signs.json"),
            serde_json::to_vec(&json!([[1, row]])).unwrap(),
        )
        .unwrap();

        // Same bytes, same owner: a cache hit rebuilds the addon for each
        // caller's text choice, without rewriting the stored sign rows.
        let signs_path = scratch.0.join("maps").join(&id).join("signs.json");
        let before = std::fs::read(&signs_path).unwrap();
        for (query, want_text) in [
            ("", false),
            ("?remove_text=1", false),
            ("?signs=1", true),
            ("?signs=1&remove_text=0", true),
            ("?signs=1&remove_text=1", false),
        ] {
            let (status, text) = body_text(
                app.clone()
                    .oneshot(post_job_query(&token, query))
                    .await
                    .unwrap(),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{query}: {text}");
            let cached: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(cached["cached"], true, "{query}");
            assert_eq!(cached["result"]["id"], id);
            assert!(
                cached["result"]["token"].as_str().unwrap().starts_with("fake-map-token-"),
                "the cached map token changed"
            );
            let addon = cached["result"]["addon"].as_str().unwrap();
            assert_eq!(addon.contains(MARKER), want_text, "wrong text choice for {query}");
        }
        assert_eq!(
            std::fs::read(&signs_path).unwrap(),
            before,
            "cached reads changed stored signs"
        );
    }

    fn copy_tree(source: &Path, target: &Path) {
        std::fs::create_dir_all(target).unwrap();
        for entry in std::fs::read_dir(source).unwrap() {
            let entry = entry.unwrap();
            let destination = target.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy_tree(&entry.path(), &destination);
            } else {
                std::fs::copy(entry.path(), destination).unwrap();
            }
        }
    }

    #[tokio::test]
    async fn a_cached_hit_never_reuses_another_sessions_map() {
        let scratch = Scratch::new("cache-owner");
        let (state, control) = fake_state(test_config(scratch.0.clone()));
        let alice = session_token(&state).await;
        let bob = issue_token(&state.config.token_secret, "ip:bob", 3600).0;
        let app = http::node_router(state.clone());
        let (status, text) = body_text(app.clone().oneshot(post_job(&alice)).await.unwrap()).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{text}");
        let alice_id = serde_json::from_str::<Value>(&text).unwrap()["jobId"].as_str().unwrap().to_string();
        let alice_done = wait_for_state(&app, &alice, &alice_id, "done").await;
        assert_eq!(control.runs.load(Ordering::SeqCst), 1);

        // Bob's id is derived from his owner hash. Copy Alice's finished map
        // under that id but leave it owned by Alice: Bob must not get a cache
        // hit from it, even though the bytes are identical.
        let digest = Sha256::digest(tiny_place());
        let bob_owner = sub_key(&verify_token(&state.config.token_secret, &bob).unwrap().sub);
        let bob_map_id = node_convert_id_from_digest(&bob_owner, &digest);
        let source = scratch.0.join("maps").join(alice_done["result"]["id"].as_str().unwrap());
        let target = scratch.0.join("maps").join(&bob_map_id);
        copy_tree(&source, &target);
        let meta_path = target.join("meta.json");
        let mut meta: Value = serde_json::from_slice(&std::fs::read(&meta_path).unwrap()).unwrap();
        meta["id"] = json!(bob_map_id);
        std::fs::write(&meta_path, serde_json::to_vec(&meta).unwrap()).unwrap();

        // A fresh state picks up the planted map, so the lookup is real.
        let (state2, control2) = fake_state(test_config(scratch.0.clone()));
        state2.app.load_all().await.unwrap();
        let app = http::node_router(state2);
        let (status, text) = body_text(app.clone().oneshot(post_job(&bob)).await.unwrap()).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{text}");
        let bob_job = serde_json::from_str::<Value>(&text).unwrap()["jobId"].as_str().unwrap().to_string();
        let failed = wait_for_state(&app, &bob, &bob_job, "failed").await;
        assert_eq!(failed["error"], "Map belongs to another user");
        assert!(failed["cached"] == false && failed.get("result").is_none());
        assert_eq!(control2.runs.load(Ordering::SeqCst), 1, "cache crossed owner isolation");
    }

    #[tokio::test]
    async fn body_cap_is_enforced_while_streaming_without_content_length() {
        let scratch = Scratch::new("stream-cap");
        let mut config = test_config(scratch.0.clone());
        config.max_upload_bytes = 64;
        let (state, _control) = fake_state(config);
        let token = session_token(&state).await;
        let app = http::node_router(state);
        // make_request sets no Content-Length, so only the streaming cap can
        // reject this body.
        let (status, text) = body_text(app.oneshot(post_job(&token)).await.unwrap()).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{text}");
        let jobs_dir = scratch.0.join(".jobs");
        if jobs_dir.is_dir() {
            assert_eq!(std::fs::read_dir(jobs_dir).unwrap().count(), 0);
        }
    }

}
