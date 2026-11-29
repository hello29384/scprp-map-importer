//! Shared state and on-disk storage.
//!
//! Layout under `DATA_DIR`:
//! ```text
//! maps/<id>/map.rbxl        the uploaded file
//! maps/<id>/pages/<n>.json  page n (rows n*PAGE ..): the finished /v1/batch
//!                           reply, rows in the lean form (see [`lean_row`])
//! maps/<id>/groups.json     the Model/Folder groups rows refer to
//! maps/<id>/signs.json      [[row number, row], ...] for rows with
//!                           SurfaceGuis, served by GET /v1/signs
//! maps/<id>/meta.json       MapMeta (origin, total, token, owner, stats)
//! maps/<id>/records.json    all rows; only maps stored before pages (they're
//!                           given pages at startup)
//! ```
//! `<id>` is the 12-hex content hash the converter produces, prefixed with
//! `g<guild-hex>-` for multi-server uploads (legacy/test maps with guild 0 keep
//! the bare hash). Re-uploading an identical file in the same guild is
//! idempotent (same id, same token, same script), unless
//! the bot's conversion code changed since (`CONVERTER`): then it's converted
//! again under the same id and token.
//!
//! In memory we keep two indexes (token -> id, id -> meta) and each served
//! map's groups. Pages are read from disk per request (the OS caches them),
//! so a big map costs no memory and no start-up delay.

use crate::config::Config;
use crate::progress::Progress;
use rbx_map::terrain::Pieces;
use rand::RngCore;
use rayon::prelude::*;
use serde::{de::IgnoredAny, Deserialize, Deserializer, Serialize};
use serde_json::{json, value::RawValue, Value};
use std::collections::HashMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;
use std::sync::{Arc, LazyLock};
use tokio::sync::{Mutex, OwnedSemaphorePermit, RwLock, Semaphore};

/// Rows per stored page (a complete `/v1/batch` reply on disk).
pub const PAGE: usize = 500;

/// Most rows one `/v1/batch` reply may carry. Newer scripts ask for four
/// stored pages at once; old ones still ask for one and see no difference.
pub const MAX_BATCH: usize = PAGE * 4;

/// Everything a request handler or command needs.
pub struct AppState {
    pub config: Config,
    pub template: &'static str,
    /// token -> map id
    tokens: RwLock<HashMap<String, String>>,
    /// id -> metadata
    maps: RwLock<HashMap<String, MapMeta>>,
    /// id -> groups (lazy, cached), for pages that start mid-way
    groups: RwLock<HashMap<String, Arc<Vec<Value>>>>,
    /// Held for read while a map's pages are served, for write only while a
    /// converted map is swapped on disk and its indexes refreshed. A reader
    /// then sees either the complete old map or the complete new one, never
    /// the gap between the two renames or new pages with stale metadata.
    swaps: RwLock<()>,
    /// Held while a map converts: one at a time, since a big map takes
    /// gigabytes of memory while converting.
    converting: Mutex<()>,
    /// Uploads waiting for `converting`, bounded by `UPLOAD_QUEUE`.
    queue: QueueGate,
    /// id -> slots for requests being served for it (`HTTP_MAX_INFLIGHT`).
    inflight: Mutex<HashMap<String, Arc<Semaphore>>>,
    /// Bytes used by stored maps, for `STORAGE_MAX_MB`.
    storage_bytes: RwLock<u64>,
    /// Per-caller-IP token buckets for `RATE_LIMIT_PER_MIN`.
    rate: Mutex<HashMap<IpAddr, RateBucket>>,
}

struct RateBucket {
    tokens: f64,
    last: Instant,
}

/// Bounds uploads waiting for the single conversion slot and reports their
/// position. `max == 0` leaves the wait unbounded.
struct QueueGate {
    waiting: AtomicUsize,
    max: usize,
}

impl QueueGate {
    fn new(max: usize) -> Self {
        Self {
            waiting: AtomicUsize::new(0),
            max,
        }
    }

    fn enter(&self) -> Result<QueueTicket<'_>, String> {
        let position = self.waiting.fetch_add(1, Ordering::SeqCst) + 1;
        if self.max > 0 && position > self.max {
            self.waiting.fetch_sub(1, Ordering::SeqCst);
            return Err(format!(
                "upload queue is full ({} waiting); try again shortly",
                self.max
            ));
        }
        Ok(QueueTicket {
            gate: self,
            position,
        })
    }

    fn leave(&self) {
        self.waiting.fetch_sub(1, Ordering::SeqCst);
    }
}

struct QueueTicket<'a> {
    gate: &'a QueueGate,
    position: usize,
}

impl QueueTicket<'_> {
    fn position(&self) -> usize {
        self.position
    }
}

impl Drop for QueueTicket<'_> {
    fn drop(&mut self) {
        self.gate.leave();
    }
}

/// Permission to serve one request for a map. Dropping it frees the slot.
pub enum PageSlot {
    /// No cap is configured (`HTTP_MAX_INFLIGHT=0`).
    Unlimited,
    /// One of the map's slots, released when the response is done. The permit
    /// is held for its Drop; nothing reads it.
    #[allow(dead_code)]
    Permit(OwnedSemaphorePermit),
}

/// Per-map metadata, persisted as `meta.json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MapMeta {
    pub id: String,
    /// Root path, e.g. `Workspace/Map` — served as the manifest `name`.
    pub name: String,
    pub origin: [f64; 3],
    pub total: usize,
    /// Bearer token the addon must present.
    pub token: String,
    /// Discord server the map belongs to. `0` for maps stored before
    /// multi-server support; those are admin-only.
    #[serde(default)]
    pub guild_id: u64,
    /// Discord user who created the map. `0` for maps stored before ownership.
    #[serde(default)]
    pub owner_id: u64,
    pub source_parts: usize,
    pub exported_parts: usize,
    pub skipped_parts: usize,
    pub unique_mesh_ids: usize,
    /// Absent in maps stored before lights were imported.
    #[serde(default)]
    pub lights: usize,
    /// Absent in maps stored before grouping.
    #[serde(default)]
    pub groups: usize,
    /// Absent in maps stored before SurfaceGuis were imported.
    #[serde(default)]
    pub surface_guis: usize,
    /// Parts with SurfaceGuis (their text is baked into the script).
    #[serde(default)]
    pub signs: usize,
    pub issue_counts: std::collections::BTreeMap<String, usize>,
    /// What went wrong that the uploader should know (terrain that came as
    /// blocks, and why).
    #[serde(default)]
    pub warnings: Vec<String>,
    /// Unix seconds when first uploaded.
    pub created_at: u64,
    /// Cheap fingerprint of the served rows. A re-conversion under the same
    /// id/token gets a new value so the addon refuses to resume over a changed
    /// map. 0 means the map was stored before versioning and is adopted.
    #[serde(default)]
    pub version: u64,
    /// The code that made it (`CONVERTER`; empty for maps stored before it
    /// was kept).
    #[serde(default)]
    pub converter: String,
    /// Hashed label of the node user who installed the map. Node-only: it
    /// survives restarts so per-user quotas still apply to old maps.
    #[serde(default)]
    pub node_sub: Option<String>,
}

impl MapMeta {
    /// Whether this user may read, rotate or delete the map. Maps are scoped to
    /// the guild they were uploaded in; legacy maps (`guild_id == 0`) and
    /// unowned maps (`owner_id == 0`) are admin-only so they can be cleaned up
    /// without letting anyone claim them.
    pub fn can_manage(&self, guild_id: u64, user_id: u64, admin: bool) -> bool {
        if self.guild_id == 0 {
            return admin;
        }
        if self.guild_id != guild_id {
            return false;
        }
        if self.owner_id == 0 {
            admin
        } else {
            self.owner_id == user_id
        }
    }
}

/// Whether a node session may manage a stored map. `sub` is the double-hashed
/// owner label stored in `node_sub`; a map without one predates node ownership
/// and is visible only to the trusted tier. Nobody can claim such a map by
/// guessing an id — an unowned map is never a normal user's map.
pub(crate) fn node_can_manage(meta: &MapMeta, sub: &str, trusted: bool) -> bool {
    if trusted {
        return true;
    }
    meta.node_sub.as_deref() == Some(sub)
}

/// What the code converting maps is (see `build.rs`): a stored map made by
/// other code is converted again when its file is uploaded again.
pub const CONVERTER: &str = env!("CONVERTER_VERSION");

/// A row read back from `signs.json` is on-disk data, not a trusted converter
/// result. The addon's startup sign builder indexes row fields directly, so a
/// single malformed entry would stop it before any sign (or the rest of the
/// addon) runs. Keep only rows whose fields it can actually use.
fn usable_sign_row(row: &Value) -> bool {
    let Some(a) = row.as_array() else { return false };
    if a.len() < 17
        || !a[0].is_string()
        || !a[1].is_string()
        || !a[2].as_array().is_some_and(|v| v.len() >= 12)
        || !a[3].as_array().is_some_and(|v| v.len() >= 3)
        || !a[4].as_array().is_some_and(|v| v.len() >= 3)
        || !a[5].is_string()
    {
        return false;
    }
    a[16]
        .as_array()
        .is_some_and(|guis| !guis.is_empty() && guis.iter().all(usable_gui_row))
}

fn usable_gui_row(g: &Value) -> bool {
    let Some(g) = g.as_array() else { return false };
    g.len() >= 11
        && g[10]
            .as_array()
            .is_some_and(|elements| elements.iter().all(|e| usable_element_row(e, 0)))
}

fn usable_element_row(e: &Value, depth: usize) -> bool {
    if depth > 16 {
        return false;
    }
    let Some(e) = e.as_array() else { return false };
    if e.len() < 15 || !e[0].is_string() {
        return false;
    }
    // `buildSignElement` sets TextLabel.Text without a protected call (that is
    // the pattern SCP:RP renders), so its detail must carry a text value.
    let text_ok = e[0].as_str() != Some("TextLabel")
        || e[13].as_array().is_some_and(|detail| !detail.is_empty());
    text_ok
        && e[14]
            .as_array()
            .is_some_and(|children| children.iter().all(|c| usable_element_row(c, depth + 1)))
}

impl AppState {
    pub fn new(config: Config, template: &'static str) -> Self {
        let queue = QueueGate::new(config.upload_queue);
        AppState {
            config,
            template,
            tokens: RwLock::new(HashMap::new()),
            maps: RwLock::new(HashMap::new()),
            groups: RwLock::new(HashMap::new()),
            swaps: RwLock::new(()),
            converting: Mutex::new(()),
            queue,
            inflight: Mutex::new(HashMap::new()),
            storage_bytes: RwLock::new(0),
            rate: Mutex::new(HashMap::new()),
        }
    }

    fn maps_dir(&self) -> PathBuf {
        self.config.data_dir.join("maps")
    }

    fn map_dir(&self, id: &str) -> PathBuf {
        self.maps_dir().join(id)
    }

    /// Scan the data directory and populate the in-memory indexes. Skips any map
    /// whose metadata can't be read, logging a warning. Maps stored before
    /// pages get theirs now (once).
    pub async fn load_all(&self) -> std::io::Result<()> {
        let dir = self.maps_dir();
        private_dir_all(&dir)?;
        let mut entries = tokio::fs::read_dir(&dir).await?;
        let mut found = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            // `<id>.tmp`: an upload that didn't finish.
            if !entry.file_type().await?.is_dir() || entry.file_name().to_string_lossy().ends_with(".tmp") {
                continue;
            }
            let meta_path = entry.path().join("meta.json");
            match tokio::fs::read(&meta_path).await {
                Ok(bytes) => match serde_json::from_slice::<MapMeta>(&bytes) {
                    Ok(meta) => found.push(meta),
                    Err(e) => eprintln!("skipping {}: bad meta.json: {e}", meta_path.display()),
                },
                Err(_) => { /* directory without meta.json (or unfinished); ignore */ }
            }
        }
        let mut storage = 0u64;
        for meta in found {
            let id = meta.id.clone();
            match self.prepare_map(meta).await {
                Ok(size) => storage += size,
                Err(e) => eprintln!("skipping map {id}: {e}"),
            }
        }
        *self.storage_bytes.write().await = storage;
        eprintln!("loaded {} map(s)", self.maps.read().await.len());
        Ok(())
    }

    /// Install a bundle extracted into `staging` (a sibling directory of the
    /// target, so the move cannot cross a filesystem). The directory swap is
    /// atomic: readers see either the complete old map or the complete new
    /// one. Anything that fails restores the old map and leaves no partial
    /// directory behind.
    pub async fn import_bundle(
        &self,
        staging: &Path,
        meta: MapMeta,
        node_owner: Option<&str>,
        trusted: bool,
    ) -> Result<(), String> {
        if !safe_map_id(&meta.id) {
            return Err("invalid map id".to_string());
        }
        // Enforce ownership before touching the disk: a bundle that claims an
        // existing id must not replace another user's map. A token already
        // pointing at a different map is rejected as well, so a crafted bundle
        // cannot hijack someone else's addon.
        if let Some(owner) = node_owner {
            if let Some(existing) = self.meta(&meta.id).await {
                if !trusted && !node_can_manage(&existing, owner, false) {
                    return Err("map belongs to another user".to_string());
                }
            }
            if let Some(other) = self.id_for_token(&meta.token).await {
                if other != meta.id {
                    return Err("token belongs to another map".to_string());
                }
            }
        }
        let maps = self.maps_dir();
        let target = self.map_dir(&meta.id);
        if !staging.is_dir() {
            return Err("bundle was not extracted".to_string());
        }
        let nonce = rand::random::<u64>();
        let backup = maps.join(format!(".{}.old-{nonce:016x}.tmp", meta.id));
        let replacing = target.is_dir();
        let old_size = if replacing {
            let dir = target.clone();
            tokio::task::spawn_blocking(move || dir_size(&dir))
                .await
                .unwrap_or(0)
        } else {
            0
        };
        let mut old_token = if replacing {
            match tokio::fs::read(target.join("meta.json")).await {
                Ok(bytes) => serde_json::from_slice::<MapMeta>(&bytes).ok().map(|m| m.token),
                Err(_) => None,
            }
        } else {
            None
        };
        if old_token.is_none() {
            old_token = self.meta(&meta.id).await.map(|m| m.token);
        }
        if replacing
            && tokio::fs::rename(&target, &backup)
                .await
                .is_err()
        {
            return Err("could not install map".to_string());
        }
        if tokio::fs::rename(staging, &target).await.is_err() {
            if replacing {
                let _ = tokio::fs::rename(&backup, &target).await;
            }
            return Err("could not install map".to_string());
        }
        if replacing {
            let _ = tokio::fs::remove_dir_all(&backup).await;
        }
        let installed = target.clone();
        let new_size = tokio::task::spawn_blocking(move || dir_size(&installed))
            .await
            .unwrap_or(0);
        {
            let mut total = self.storage_bytes.write().await;
            *total = total.saturating_sub(old_size).saturating_add(new_size);
        }
        // Remove the replaced map's token in the same critical section that
        // installs the new one: no request can look up a stale token between
        // the two writes.
        {
            let mut tokens = self.tokens.write().await;
            if let Some(old) = &old_token {
                if old != &meta.token {
                    tokens.remove(old);
                }
            }
            tokens.insert(meta.token.clone(), meta.id.clone());
        }
        self.maps.write().await.insert(meta.id.clone(), meta.clone());
        self.groups.write().await.remove(&meta.id);
        Ok(())
    }

    /// Load exactly one stored map into the indexes. The desktop server uses
    /// this so old maps in the same data directory are not exposed by the
    /// current tunnel.
    pub async fn load_one(&self, id: &str) -> std::io::Result<Option<MapMeta>> {
        if !safe_map_id(id) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "map id contains invalid characters",
            ));
        }
        let bytes = match tokio::fs::read(self.map_dir(id).join("meta.json")).await {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let meta: MapMeta = serde_json::from_slice(&bytes)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        if meta.id != id {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "meta.json id does not match its directory",
            ));
        }
        let size = self.prepare_map(meta.clone()).await?;
        *self.storage_bytes.write().await += size;
        Ok(Some(meta))
    }

    /// Make a stored map servable (migrating legacy pages if needed) and return
    /// its size on disk.
    async fn prepare_map(&self, meta: MapMeta) -> std::io::Result<u64> {
        let map_dir = self.map_dir(&meta.id);
        if !map_dir.join("pages").is_dir() {
            eprintln!("map {}: preparing its pages (once)...", meta.id);
            let (id, total) = (meta.id.clone(), meta.total);
            let pages_dir = map_dir.clone();
            let converted = tokio::task::spawn_blocking(move || pages_from_records(&pages_dir, &id, total))
                .await
                .map_err(std::io::Error::other)?;
            converted.map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        }
        let size = dir_size(&map_dir);
        self.tokens.write().await.insert(meta.token.clone(), meta.id.clone());
        self.maps.write().await.insert(meta.id.clone(), meta);
        Ok(size)
    }

    /// Look up the map id for a bearer token.
    pub async fn id_for_token(&self, token: &str) -> Option<String> {
        self.tokens.read().await.get(token).cloned()
    }

    /// Fetch a map's metadata by id.
    pub async fn meta(&self, id: &str) -> Option<MapMeta> {
        self.maps.read().await.get(id).cloned()
    }

    /// Total number of stored maps, for the node-wide cap.
    pub async fn map_count(&self) -> usize {
        self.maps.read().await.len()
    }

    /// Total on-disk bytes of all stored maps, for the node-wide cap.
    pub async fn total_bytes(&self) -> u64 {
        *self.storage_bytes.read().await
    }

    /// Take one of a map's request slots, or `None` when they're all in use.
    /// Slots are per map, so one map (or a leaked token) can't crowd out the
    /// rest. `HTTP_MAX_INFLIGHT=0` serves without a cap.
    pub async fn page_slot(&self, id: &str) -> Option<PageSlot> {
        let limit = self.config.http_max_inflight;
        if limit == 0 {
            return Some(PageSlot::Unlimited);
        }
        let slots = {
            let mut inflight = self.inflight.lock().await;
            inflight
                .entry(id.to_string())
                .or_insert_with(|| Arc::new(Semaphore::new(limit)))
                .clone()
        };
        slots.try_acquire_owned().ok().map(PageSlot::Permit)
    }

    /// Maps this caller may manage. Admins see all (and can clean up legacy
    /// unowned maps); everyone else sees only their own.
    pub async fn all_meta_for(&self, guild_id: u64, user_id: u64, admin: bool) -> Vec<MapMeta> {
        let mut v: Vec<MapMeta> = self
            .maps
            .read()
            .await
            .values()
            .filter(|m| m.can_manage(guild_id, user_id, admin))
            .cloned()
            .collect();
        v.sort_by_key(|m| std::cmp::Reverse(m.created_at));
        v
    }

    /// Number of maps stored for one guild.
    pub async fn guild_map_count(&self, guild_id: u64) -> usize {
        self.maps
            .read()
            .await
            .values()
            .filter(|m| m.guild_id == guild_id)
            .count()
    }

    /// Number of maps owned by one user in one guild.
    pub async fn owner_map_count(&self, guild_id: u64, owner_id: u64) -> usize {
        self.maps
            .read()
            .await
            .values()
            .filter(|m| m.guild_id == guild_id && m.owner_id == owner_id)
            .count()
    }

    /// Bytes stored for one guild.
    pub async fn guild_bytes(&self, guild_id: u64) -> u64 {
        let ids: Vec<String> = self
            .maps
            .read()
            .await
            .values()
            .filter(|m| m.guild_id == guild_id)
            .map(|m| m.id.clone())
            .collect();
        let mut total = 0;
        for id in ids {
            total += self.map_bytes(&id).await;
        }
        total
    }

    /// Bytes used by the maps this caller may see (their guild / their maps).
    pub async fn storage_bytes_for(&self, guild_id: u64, user_id: u64, admin: bool) -> u64 {
        let mut total = 0;
        for meta in self.all_meta_for(guild_id, user_id, admin).await {
            total += self.map_bytes(&meta.id).await;
        }
        total
    }

    /// Map count and on-disk bytes owned by one node user (identified by the
    /// hashed `sub` stored in each map's metadata). Quotas use this so they
    /// survive a restart of the node.
    pub async fn node_usage(&self, sub: &str) -> (usize, u64) {
        let ids: Vec<String> = self
            .maps
            .read()
            .await
            .values()
            .filter(|meta| meta.node_sub.as_deref() == Some(sub))
            .map(|meta| meta.id.clone())
            .collect();
        let mut bytes = 0u64;
        for id in &ids {
            bytes = bytes.saturating_add(self.map_bytes(id).await);
        }
        (ids.len(), bytes)
    }

    /// Maps visible to one node session, newest first. Normal sessions see
    /// only maps whose stored `node_sub` matches theirs; the trusted tier can
    /// see every map, including old ones that have no owner label at all.
    pub async fn node_maps_for(&self, sub: &str, trusted: bool) -> Vec<MapMeta> {
        let mut v: Vec<MapMeta> = self
            .maps
            .read()
            .await
            .values()
            .filter(|meta| node_can_manage(meta, sub, trusted))
            .cloned()
            .collect();
        v.sort_by_key(|m| std::cmp::Reverse(m.created_at));
        v
    }

    pub async fn node_script_for_mode(
        &self,
        id: &str,
        sub: &str,
        trusted: bool,
        signs: bool,
    ) -> Result<Option<String>, String> {
        let Some(meta) = self.meta(id).await else {
            return Ok(None);
        };
        if !node_can_manage(&meta, sub, trusted) {
            return Ok(None);
        }
        Ok(Some(self.build_script(&meta, signs).await?))
    }

    /// Remove a node map, returning `false` when the id is unknown or belongs
    /// to someone else. The shared `revoke` takes it out of both indexes, the
    /// in-flight table and `storage_bytes`, so per-user quotas free up at once.
    pub async fn node_revoke(&self, id: &str, sub: &str, trusted: bool) -> Result<bool, String> {
        let Some(meta) = self.meta(id).await else {
            return Ok(false);
        };
        if !node_can_manage(&meta, sub, trusted) {
            return Ok(false);
        }
        self.revoke(id).await
    }

    /// Bytes used by one stored map (0 for an unknown id).
    pub async fn map_bytes(&self, id: &str) -> u64 {
        let dir = self.map_dir(id);
        tokio::task::spawn_blocking(move || dir_size(&dir))
            .await
            .unwrap_or(0)
    }

    /// Build the addon for an existing map, or `None` when the id is unknown.
    pub async fn script_for(
        &self,
        id: &str,
        signs: bool,
        guild_id: u64,
        user_id: u64,
        admin: bool,
    ) -> Result<Option<String>, String> {
        match self.meta(id).await {
            Some(meta) if meta.can_manage(guild_id, user_id, admin) => {
                Ok(Some(self.build_script(&meta, signs).await?))
            }
            Some(_) => Err("that map belongs to another user".to_string()),
            None => Ok(None),
        }
    }

    /// Take one request token for `ip`. False when its per-minute bucket is
    /// empty; the bucket refills at `RATE_LIMIT_PER_MIN / 60` per second.
    pub async fn allow_request(&self, ip: IpAddr) -> bool {
        let limit = self.config.rate_limit_per_min;
        if limit == 0 {
            return true;
        }
        let now = Instant::now();
        let mut buckets = self.rate.lock().await;
        // Keep a leaked-token spray from growing the map forever.
        if buckets.len() > 4096 {
            buckets.retain(|_, b| now.duration_since(b.last).as_secs() < 300);
        }
        let bucket = buckets.entry(ip).or_insert(RateBucket {
            tokens: limit as f64,
            last: now,
        });
        let elapsed = now.duration_since(bucket.last).as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed * (limit as f64 / 60.0)).min(limit as f64);
        bucket.last = now;
        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    /// A map's groups, loaded and cached on first use.
    async fn groups(&self, id: &str) -> std::io::Result<Arc<Vec<Value>>> {
        if let Some(groups) = self.groups.read().await.get(id) {
            return Ok(groups.clone());
        }
        let groups = match read_json_array(&self.map_dir(id).join("groups.json")).await {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            other => other?,
        };
        let groups = Arc::new(groups);
        self.groups.write().await.insert(id.to_string(), groups.clone());
        Ok(groups)
    }

    /// The `/v1/batch` reply for rows `start..` (at most `limit`, capped at
    /// [`MAX_BATCH`]). `lean` rows for scripts that ask for them (`v=2`), the
    /// full 17 fields otherwise. Up to `limit <= PAGE` this reads one stored
    /// page; a bigger `limit` joins consecutive pages so the loader needs far
    /// fewer round trips. A whole lean page is still sent straight from disk.
    pub async fn page(&self, meta: &MapMeta, start: usize, limit: usize, lean: bool) -> std::io::Result<Vec<u8>> {
        // Wait out a conversion's swap: the caller may have cloned `meta`
        // before it completed, so take the live one under the same gate that
        // keeps the pages on disk and the index in step with each other.
        let _swap = self.swaps.read().await;
        let live = self.meta(&meta.id).await;
        let meta = live.as_ref().unwrap_or(meta);
        let limit = limit.min(MAX_BATCH);
        let (id, total) = (meta.id.clone(), meta.total);
        if limit <= PAGE {
            let path = self.map_dir(&meta.id).join("pages").join(format!("{}.json", start / PAGE));
            let bytes = tokio::fs::read(&path).await?;
            if lean && start.is_multiple_of(PAGE) && limit >= PAGE {
                return Ok(bytes);
            }
            let groups = self.groups(&meta.id).await?;
            return tokio::task::spawn_blocking(move || {
                let page: Value = serde_json::from_slice(&bytes)?;
                let rows = page["items"].as_array().cloned().unwrap_or_default();
                let offset = start % PAGE;
                let end = (offset + limit).min(rows.len());
                let mut items: Vec<Value> = rows.get(offset..end).unwrap_or_default().to_vec();
                if !lean {
                    items.iter_mut().for_each(full_row);
                }
                Ok(serde_json::to_vec(&batch_reply(&id, start, total, items, &groups))?)
            })
            .await?;
        }
        let groups = self.groups(&meta.id).await?;
        let dir = self.map_dir(&meta.id).join("pages");
        let want = limit.min(total.saturating_sub(start));
        if want == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "cursor past end"));
        }
        if lean {
            let raw_dir = dir.clone();
            let raw_id = id.clone();
            let raw_groups = groups.clone();
            if let Some(reply) =
                tokio::task::spawn_blocking(move || raw_multi_page(&raw_dir, &raw_id, start, want, total, &raw_groups))
                    .await
                    .map_err(std::io::Error::other)??
            {
                return Ok(reply);
            }
        }
        tokio::task::spawn_blocking(move || {
            let mut items: Vec<Value> = Vec::with_capacity(want);
            let mut page_no = start / PAGE;
            let mut offset = start % PAGE;
            while items.len() < want {
                let bytes = std::fs::read(dir.join(format!("{page_no}.json")))?;
                let page: Value = serde_json::from_slice(&bytes)?;
                let rows = page["items"].as_array().ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, "page has no items")
                })?;
                let begin = offset.min(rows.len());
                let take = (want - items.len()).min(rows.len() - begin);
                if take == 0 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "pages ended before the requested rows",
                    ));
                }
                items.extend_from_slice(&rows[begin..begin + take]);
                page_no += 1;
                offset = 0;
            }
            if !lean {
                items.iter_mut().for_each(full_row);
            }
            Ok(serde_json::to_vec(&batch_reply(&id, start, total, items, &groups))?)
        })
        .await?
    }

    /// The `/v1/signs` reply: the map's sign rows (row number, full row).
    /// Kept for addons generated before sign text was embedded; new addons
    /// never call it. Maps stored before signs were extracted have no file
    /// and report an empty table rather than failing the load.
    pub async fn signs_reply(&self, meta: &MapMeta) -> std::io::Result<Vec<u8>> {
        let path = self.map_dir(&meta.id).join("signs.json");
        let id = meta.id.clone();
        tokio::task::spawn_blocking(move || write_signs_reply(&path, &id))
            .await
            .unwrap_or_else(|e| Err(std::io::Error::other(e)))
    }

    /// The map's top-down preview PNG, when it has one.
    pub async fn preview(&self, meta: &MapMeta) -> Option<Vec<u8>> {
        tokio::fs::read(self.map_dir(&meta.id).join("preview.png")).await.ok()
    }

    /// The public URL baked into an addon script.
    pub fn base_url(&self) -> &str {
        &self.config.public_base_url
    }

    /// Add (or return the existing) map for these bytes. Returns the metadata
    /// and the finished addon script, with signs fetched at load time if
    /// `signs`.
    /// Terrain meshes are cut into pieces as `pieces` says (else as the config
    /// does); a map with small pieces is a map of its own (its id ends in
    /// `-small`), so both can be tried.
    // The upload pipeline genuinely needs these inputs; splitting them into a
    // builder would add more ceremony than it removes.
    #[allow(clippy::too_many_arguments)]
    pub async fn add_map(
        &self,
        bytes: Vec<u8>,
        signs: bool,
        pieces: Option<Pieces>,
        root: Option<String>,
        guild_id: u64,
        owner_id: u64,
        progress: &Progress,
    ) -> Result<(MapMeta, String), String> {
        self.add_map_inner(bytes, signs, pieces, root, guild_id, owner_id, progress, false, None)
            .await
    }

    /// Convert a local desktop map, always rebuilding it under the existing
    /// id/token. Desktop users may have added or corrected their Roblox key
    /// since the last run; the normal idempotent upload path would otherwise
    /// keep serving the old box-only conversion.
    pub async fn add_local_map(
        &self,
        bytes: Vec<u8>,
        root: Option<String>,
        progress: &Progress,
    ) -> Result<(MapMeta, String), String> {
        self.add_map_inner(bytes, true, None, root, 0, 0, progress, true, None)
            .await
    }

    /// Convert a map for a node session. The owner label is woven into both the
    /// id and the metadata, so two users uploading identical files cannot
    /// collide or claim each other's map (`guild_id`/`owner_id` are both 0 for
    /// node maps and are not a usable identity).
    pub async fn add_node_map(
        &self,
        bytes: Vec<u8>,
        node_sub: &str,
        progress: &Progress,
    ) -> Result<(MapMeta, String), String> {
        self.add_map_inner(bytes, true, None, None, 0, 0, progress, true, Some(node_sub))
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn add_map_inner(
        &self,
        bytes: Vec<u8>,
        signs: bool,
        pieces: Option<Pieces>,
        root: Option<String>,
        guild_id: u64,
        owner_id: u64,
        progress: &Progress,
        force: bool,
        node_sub: Option<&str>,
    ) -> Result<(MapMeta, String), String> {
        let pieces = pieces.unwrap_or(self.config.terrain_pieces);
        let root = root.map(|root| root.trim().to_string()).filter(|root| !root.is_empty());
        let base = match pieces {
            Pieces::Wide => content_id(&bytes),
            Pieces::Small => format!("{}-small", content_id(&bytes)),
        };
        // An explicit root is a different map (a file can hold several), so
        // it gets its own id. Default-root maps keep the content id. Maps are
        // scoped to their guild, so two servers can upload the same file
        // without sharing an id or token (guild 0 is the legacy/test form).
        let base = match &root {
            Some(root) => format!("{base}{}", root_id(root)),
            None => base,
        };
        // Node maps carry a per-owner prefix: identical place files from two
        // sessions now resolve to different ids instead of sharing a content
        // hash. The prefix is hex-only so `safe_map_id` still accepts it.
        let base = match node_sub {
            Some(sub) => {
                let prefix: String = sub.chars().filter(|c| c.is_ascii_hexdigit()).take(12).collect();
                if prefix.is_empty() {
                    return Err("invalid node owner label".to_string());
                }
                format!("n{prefix}-{base}")
            }
            None => base,
        };
        let id = if guild_id == 0 {
            base
        } else {
            format!("g{guild_id:x}-{base}")
        };

        // Idempotent: identical file already stored by this code. The script
        // is rebuilt, so re-uploading can switch signs on or off. Stored by
        // other code (the bot updated since), it's converted again, keeping
        // its token so the addon scripts already handed out still work.
        if !force {
            if let Some(meta) = self.meta(&id).await.filter(|m| m.converter == CONVERTER) {
                self.check_existing_owner(&meta, guild_id, owner_id, node_sub).await?;
                let script = self.build_script(&meta, signs).await?;
                return Ok((meta, script));
            }
        }
        let _turn = match self.converting.try_lock() {
            Ok(turn) => turn,
            Err(_) => {
                let ticket = self.queue.enter()?;
                progress.stage(format!("Queued at position {}", ticket.position()));
                let turn = self.converting.lock().await;
                drop(ticket);
                turn
            }
        };
        // It may have been added while this upload waited its turn.
        let stored = self.meta(&id).await;
        if !force {
            if let Some(meta) = stored.clone().filter(|m| m.converter == CONVERTER) {
                self.check_existing_owner(&meta, guild_id, owner_id, node_sub).await?;
                let script = self.build_script(&meta, signs).await?;
                return Ok((meta, script));
            }
        }
        if let Some(meta) = stored.clone() {
            // Old-converter map: replace it, but only for its owner.
            self.check_existing_owner(&meta, guild_id, owner_id, node_sub).await?;
        }
        let replacing = stored.is_some();
        if self.config.guild_max_maps > 0 && !replacing {
            let count = self.guild_map_count(guild_id).await;
            if count >= self.config.guild_max_maps {
                return Err(format!(
                    "this server's map limit reached ({}/{}); delete a map first",
                    count, self.config.guild_max_maps
                ));
            }
        }
        if self.config.user_max_maps > 0 && !replacing && owner_id != 0 {
            let count = self.owner_map_count(guild_id, owner_id).await;
            if count >= self.config.user_max_maps {
                return Err(format!(
                    "your map limit reached ({}/{}); delete a map first",
                    count, self.config.user_max_maps
                ));
            }
        }
        if self.config.max_maps > 0 {
            let maps = self.maps.read().await;
            if maps.len() >= self.config.max_maps && !maps.contains_key(&id) {
                return Err(format!(
                    "map limit reached ({}/{}); revoke a map first",
                    maps.len(),
                    self.config.max_maps
                ));
            }
        }

        // Convert (parse + normalise). This is the potentially slow part, so
        // it runs off the async threads.
        progress.stage("Reading the map");
        let bytes = Arc::new(bytes);
        let source = bytes.clone();
        let mesh_collision = self.config.mesh_collision;
        let requested_root = root.clone();
        let mut map = tokio::task::spawn_blocking(move || {
            rbx_map::load(&source, requested_root.as_deref(), Default::default(), mesh_collision)
        })
            .await
            .map_err(|e| format!("could not convert map: {e}"))?
            .map_err(|e| format!("could not convert map: {e}"))?;
        map.id = id;

        // Terrain's meshes and colliders are worked out in the background
        // meanwhile (it's seconds of work; the steps before it mostly wait on
        // Roblox). Uploaded, and added to the map, after them as before.
        let terrain_group = map.terrain.as_ref().map(|t| Value::from(t.group));
        let mut warnings: Vec<String> = Vec::new();
        let terrain = map.terrain.take().map(|terrain| crate::terrain_assets::start(&self.config, terrain, pieces));

        // Swap union boxes for the unions' real parts, where we can get them.
        let (mut map, unions) = crate::union_assets::rebuild(&self.config, map, progress).await?;
        if let Some(e) = &unions.error {
            eprintln!(
                "map {}: {} union asset(s) failed, first: {e}",
                map.id, unions.failed_assets
            );
        }
        if let Some(e) = &unions.shape_problem {
            eprintln!(
                "map {}: {} union asset(s) have a shape that can't be read, first: {e}",
                map.id, unions.unreadable_shapes
            );
            map.issue_counts.insert("union_shapes_unreadable".into(), unions.unreadable_shapes);
        }
        if unions.legacy_assets > 0 {
            eprintln!(
                "map {}: {} old-style union asset(s) can't be rebuilt (parts only in Roblox's old CSG storage); \
                 those unions stay boxes",
                map.id, unions.legacy_assets
            );
        }
        note_union_cache_refetch(&map.id, &mut map.issue_counts, &unions);

        // Lights hanging from Attachments get an invisible part of their own
        // there (in SCP:RP lights sit on parts; at the part's centre they'd
        // be buried in the fixture).
        let holders = rbx_map::lights::attachment_lights(&mut map.items);
        if holders > 0 {
            map.issue_counts.insert("light_holders".into(), holders);
        }
        // And fitted to SCP:RP's lighting from the map's own: brighter,
        // reaching further, from a dark map.
        let suited = rbx_map::lights::suit_lights(&mut map.items, map.lighting.as_ref(), self.config.light_boost);
        if suited.brightened > 0 {
            map.issue_counts.insert("lights_brightened".into(), suited.brightened);
            map.issue_counts.insert("light_boost_percent".into(), (suited.factor * 100.0).round() as usize);
        }

        // DoubleSided MeshParts get uploaded copies of their meshes with
        // back faces (a SpecialMesh can't be double-sided).
        let doubled = crate::double_sided::apply(&self.config, &mut map.items, progress).await;
        if doubled > 0 {
            map.issue_counts.insert("double_sided_fixed".into(), doubled);
        }

        // Small unions and narrow carved cylinders (pipes, hoops) as one part
        // each wearing an uploaded mesh of their shape.
        let meshed = crate::carved_meshes::apply(&self.config, &mut map.items, progress).await;
        for (note, count) in [
            ("union_meshes", meshed.unions),
            ("union_whole_shapes", meshed.whole_unions),
            ("carved_meshes", meshed.carved),
            ("meshes_as_parts", meshed.fell_back),
        ] {
            if count > 0 {
                map.issue_counts.insert(note.into(), count);
            }
        }
        if meshed.fell_back > 0 {
            if let Some(e) = &meshed.error {
                eprintln!("map {}: {} meshed part(s) loaded as parts instead: {e}", map.id, meshed.fell_back);
            }
        }

        // Terrain: uploaded meshes plus colliders, or blocks. After the map's
        // parts (union rows are numbered by position, so not before the
        // rebuild).
        if let Some(terrain) = terrain {
            let (rows, report) = crate::terrain_assets::build(&self.config, terrain, progress).await;
            if let Some(e) = &report.error {
                let warning = if report.meshes == 0 {
                    format!("Terrain loaded as blocks: its meshes couldn't be uploaded to Roblox ({e})")
                } else {
                    format!(
                        "{} of {} terrain pieces couldn't be uploaded to Roblox and load as blocks there ({e}); \
                         uploading the map again tries them again",
                        report.failed_pieces,
                        report.meshes + report.failed_pieces
                    )
                };
                eprintln!("map {}: {warning}", map.id);
                warnings.push(warning);
            }
            for (note, count) in [
                ("terrain_new_uploads", report.uploaded),
                ("terrain_in_review", report.reviewing),
                ("terrain_pieces_as_blocks", report.failed_pieces),
            ] {
                if count > 0 {
                    map.issue_counts.insert(note.into(), count);
                }
            }
            map.items.extend(rows);
        }

        // Optimise, separate faces, make the pages and save everything.
        progress.stage("Optimising and saving the map");
        let old_token = stored.as_ref().map(|m| m.token.clone());
        let token = old_token.clone().unwrap_or_else(new_token);
        let old_dir = self.map_dir(&map.id);
        let old_size = tokio::task::spawn_blocking(move || dir_size(&old_dir))
            .await
            .unwrap_or(0);
        let old_guild_bytes = if self.config.guild_storage_max_bytes > 0 {
            self.guild_bytes(guild_id).await
        } else {
            0
        };
        let dir = self.map_dir(&map.id);
        let finish_token = token.clone();
        let finish_owner = node_sub.map(str::to_string);
        let (meta, staging) = tokio::task::spawn_blocking(move || {
            finish(
                map,
                terrain_group,
                warnings,
                finish_token,
                guild_id,
                owner_id,
                &bytes,
                &dir,
                finish_owner,
            )
        })
            .await
            .map_err(|e| format!("could not finish map: {e}"))??;

        let size_dir = staging.clone();
        let new_size = tokio::task::spawn_blocking(move || dir_size(&size_dir))
            .await
            .unwrap_or(0);
        self.install_converted(&staging, &meta, old_token, old_size, new_size, old_guild_bytes)
            .await?;

        progress.stage("Making the script");
        let script = self.build_script(&meta, signs).await?;
        Ok((meta, script))
    }

    /// Swap a finished conversion's staging folder over the live map, then
    /// install its metadata. The folder swap is the same backup dance as
    /// `import_bundle`: the live path always names a whole map, and a failed
    /// second rename restores the old directory. Readers are held outside
    /// the gate until both the disk and the indexes agree, so they cannot
    /// see a missing page or pair new pages with the old `total`.
    #[allow(clippy::too_many_arguments)]
    async fn install_converted(
        &self,
        staging: &Path,
        meta: &MapMeta,
        old_token: Option<String>,
        old_size: u64,
        new_size: u64,
        old_guild_bytes: u64,
    ) -> Result<(), String> {
        let _swap = self.swaps.write().await;
        let dir = self.map_dir(&meta.id);
        let replacing = dir.is_dir();

        // Check the caps while the live map is still intact. A re-conversion
        // may replace a map that already exceeds a lowered cap; a new map
        // that cannot fit leaves only its staging folder to clean up.
        {
            let total = self.storage_bytes.read().await;
            let global_projected = (*total).saturating_sub(old_size).saturating_add(new_size);
            let guild_projected = old_guild_bytes
                .saturating_sub(old_size)
                .saturating_add(new_size);
            let global_over = self.config.storage_max_bytes > 0
                && old_size == 0
                && global_projected > self.config.storage_max_bytes;
            let guild_over = self.config.guild_storage_max_bytes > 0
                && old_size == 0
                && guild_projected > self.config.guild_storage_max_bytes;
            if global_over || guild_over {
                drop(total);
                let _ = tokio::fs::remove_dir_all(staging).await;
                return Err(if guild_over {
                    format!(
                        "this server's storage limit reached: the map would bring the server to {:.1} MB, the limit is {:.1} MB; delete a map first",
                        guild_projected as f64 / 1048576.0,
                        self.config.guild_storage_max_bytes as f64 / 1048576.0
                    )
                } else {
                    format!(
                        "storage limit reached: this map would use {:.1} MB, the limit is {:.1} MB; revoke a map first",
                        global_projected as f64 / 1048576.0,
                        self.config.storage_max_bytes as f64 / 1048576.0
                    )
                });
            }
        }

        // Sibling of the target, so neither rename crosses a filesystem. Its
        // `.tmp` suffix keeps `load_all` from mistaking it for a stored map.
        let backup = dir.with_extension(format!("old-{:016x}.tmp", rand::random::<u64>()));
        if replacing && tokio::fs::rename(&dir, &backup).await.is_err() {
            return Err("could not install map".to_string());
        }
        if tokio::fs::rename(staging, &dir).await.is_err() {
            if replacing {
                let _ = tokio::fs::rename(&backup, &dir).await;
            }
            return Err("could not install map".to_string());
        }
        if replacing {
            let _ = tokio::fs::remove_dir_all(&backup).await;
        }

        // One critical section: storage accounting, the replaced token, the
        // new metadata and its (now stale) groups cache move together. No
        // reader holds the gate here, so none can observe a half update.
        let (mut tokens, mut maps, mut groups, mut bytes) = tokio::join!(
            self.tokens.write(),
            self.maps.write(),
            self.groups.write(),
            self.storage_bytes.write()
        );
        *bytes = (*bytes).saturating_sub(old_size).saturating_add(new_size);
        if let Some(old) = &old_token {
            if old != &meta.token {
                tokens.remove(old);
            }
        }
        tokens.insert(meta.token.clone(), meta.id.clone());
        maps.insert(meta.id.clone(), meta.clone());
        groups.remove(&meta.id);
        Ok(())
    }

    /// Revoke a map: remove it from disk and both indexes. Returns whether it
    /// existed.
    pub async fn revoke(&self, id: &str) -> Result<bool, String> {
        let meta = match self.meta(id).await {
            Some(m) => m,
            None => return Ok(false),
        };
        // Out of the indexes first, so no page is served while it's deleted.
        self.tokens.write().await.remove(&meta.token);
        self.maps.write().await.remove(id);
        self.groups.write().await.remove(id);
        self.inflight.lock().await.remove(id);
        let dir = self.map_dir(id);
        let size_dir = dir.clone();
        let size = tokio::task::spawn_blocking(move || dir_size(&size_dir))
            .await
            .unwrap_or(0);
        if dir.exists() {
            tokio::fs::remove_dir_all(&dir)
                .await
                .map_err(|e| format!("removing {} failed: {e}", dir.display()))?;
        }
        let mut total = self.storage_bytes.write().await;
        *total = total.saturating_sub(size);
        Ok(true)
    }

    /// Rotate a map's bearer token: keep the stored map, invalidate the old
    /// script, and return the rebuilt addon with the new token. The map's
    /// pages and files are untouched.
    pub async fn rotate(
        &self,
        id: &str,
        signs: bool,
        guild_id: u64,
        user_id: u64,
        admin: bool,
    ) -> Result<Option<(MapMeta, String)>, String> {
        // Serialise with uploads: both rewrite a map's metadata.
        let _guard = self.converting.lock().await;
        let Some(mut meta) = self.meta(id).await else {
            return Ok(None);
        };
        if !meta.can_manage(guild_id, user_id, admin) {
            return Err("that map belongs to another user".to_string());
        }
        let old_token = std::mem::replace(&mut meta.token, new_token());
        let script = self.build_script(&meta, signs).await?;
        // Update the indexes before the metadata reaches disk: a reader racing
        // the rotation must never see the new token on disk while the old one
        // is still the live key, and a crash here leaves disk and memory
        // agreeing on the old token.
        {
            let mut tokens = self.tokens.write().await;
            tokens.remove(&old_token);
            tokens.insert(meta.token.clone(), meta.id.clone());
        }
        self.persist_meta(&meta).await?;
        self.maps.write().await.insert(meta.id.clone(), meta.clone());
        Ok(Some((meta, script)))
    }

    /// Write a map's `meta.json` (used when ownership or the token changes).
    async fn persist_meta(&self, meta: &MapMeta) -> Result<(), String> {
        let path = self.map_dir(&meta.id).join("meta.json");
        let bytes =
            serde_json::to_vec(meta).map_err(|e| format!("could not encode metadata: {e}"))?;
        tokio::task::spawn_blocking(move || private_write(&path, &bytes))
            .await
            .map_err(|_| "could not save metadata".to_string())?
            .map_err(|e| format!("could not save metadata: {e}"))
    }

    /// Enforce guild and user ownership of an existing map. There is no
    /// implicit claim: unowned/legacy maps stay admin-only.
    async fn check_existing_owner(
        &self,
        meta: &MapMeta,
        guild_id: u64,
        owner_id: u64,
        node_sub: Option<&str>,
    ) -> Result<(), String> {
        // Node maps all have guild/owner 0; comparing those alone would let
        // any session replace any other session's converted map.
        if let Some(sub) = node_sub {
            if meta.node_sub.as_deref() != Some(sub) {
                return Err("that map belongs to another user".to_string());
            }
            return Ok(());
        }
        if meta.guild_id != guild_id || meta.owner_id != owner_id {
            return Err("that map belongs to another user".to_string());
        }
        Ok(())
    }

    /// Build the addon script for a map. With `signs`, the rows saved in
    /// `signs.json` are baked into the script so the addon can build its sign
    /// parts (text included) at startup — SCP:RP only shows TextLabel text set
    /// before the addon yields. Without it, `SIGNS` is empty: the loader draws
    /// the sign rows during the map load with their labels hidden. Nothing is
    /// fetched from `/v1/signs` at runtime; that route stays for older addons.
    async fn build_script(&self, meta: &MapMeta, signs: bool) -> Result<String, String> {
        // `signs.json` is streamed a row at a time: a map with many signs must
        // not need the whole file, a parsed Value tree and several joined
        // strings in memory at once. The addon still carries every usable row.
        let (embedded, has_signs) = if signs {
            let path = self.map_dir(&meta.id).join("signs.json");
            let id = meta.id.clone();
            match tokio::task::spawn_blocking(move || read_sign_table(&path, &id)).await {
                Ok(Ok(rows)) => rows,
                Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                    (empty_sign_table(&meta.id), false)
                }
                // A damaged file must not fail the whole addon: those signs
                // simply load with their text hidden, like any other row.
                Ok(Err(e)) if e.kind() == std::io::ErrorKind::InvalidData => {
                    eprintln!("map {}: ignoring damaged signs.json", meta.id);
                    (empty_sign_table(&meta.id), false)
                }
                Ok(Err(_)) | Err(_) => {
                    eprintln!("map {}: could not read signs.json", meta.id);
                    (empty_sign_table(&meta.id), false)
                }
            }
        } else {
            (empty_sign_table(&meta.id), false)
        };
        // `has_signs` follows what was actually baked in: a requested sign
        // build with no usable rows still produces a no-text addon. The map id
        // lets the addon find its own sign folder after a restart.
        lua_obfuscate::build_addon_late_signs(
            self.template,
            self.base_url(),
            &meta.token,
            embedded,
            has_signs,
        )
    }
}

/// The CPU-heavy end of an upload: optimise the rows, separate faces, work
/// out the upload notes, and write the map's files into a sibling staging
/// folder. The caller swaps that folder into place under `swaps`, so a map is
/// never half there and no reader sees the gap between the two renames.
#[allow(clippy::too_many_arguments)]
fn finish(
    mut map: rbx_map::MapData,
    terrain_group: Option<Value>,
    warnings: Vec<String>,
    token: String,
    guild_id: u64,
    owner_id: u64,
    bytes: &[u8],
    dir: &Path,
    node_sub: Option<String>,
) -> Result<(MapMeta, PathBuf), String> {
    // Drop what can't be seen or touched and merge lined-up lookalikes.
    let (items, optimized) = rbx_map::optimize(std::mem::take(&mut map.items));
    map.items = items;
    map.exported_parts = map.items.len();
    if let Some(group) = terrain_group {
        let (mut meshes, mut colliders, mut blocks) = (0, 0, 0);
        for row in map.items.iter().filter(|row| row.get(15) == Some(&group)) {
            if row.get(11).is_some_and(Value::is_array) {
                meshes += 1;
            } else if row[0] == "TerrainCollider" {
                colliders += 1;
            } else {
                blocks += 1;
            }
        }
        for (note, count) in [("terrain_meshes", meshes), ("terrain_colliders", colliders), ("terrain_blocks", blocks)] {
            if count > 0 {
                map.issue_counts.insert(note.into(), count);
            }
        }
    }
    for (note, count) in [
        ("hidden_removed", optimized.hidden),
        ("duplicates_removed", optimized.duplicates),
        ("parts_merged", optimized.merged),
    ] {
        if count > 0 {
            map.issue_counts.insert(note.into(), count);
        }
    }

    // Pull apart flush, overlapping faces that would flicker in game.
    let separated = rbx_map::separate_faces(&mut map.items);
    if separated > 0 {
        map.issue_counts.insert("faces_separated".into(), separated);
    }
    map.items.par_iter_mut().for_each(compact_numbers);

    // The loader walks pages in this order, so build what's nearest the
    // spawn (the map origin) first: players get a usable area instead of
    // waiting for the far side of a big map.
    order_near_origin(&mut map.items, map.origin);

    let preview = crate::preview::render(&map.items);
    let sign_count = map
        .items
        .iter()
        .filter(|row| row.get(16).and_then(Value::as_array).is_some_and(|guis| !guis.is_empty()))
        .count();

    let meta = MapMeta {
        id: map.id.clone(),
        name: map.root_path.clone(),
        origin: map.origin,
        total: map.items.len(),
        token,
        guild_id,
        owner_id,
        source_parts: map.source_parts,
        exported_parts: map.exported_parts,
        skipped_parts: map.skipped_parts,
        unique_mesh_ids: map.unique_mesh_ids,
        lights: map.lights,
        groups: map.groups.len(),
        surface_guis: map.surface_guis,
        signs: sign_count,
        issue_counts: map.issue_counts.clone(),
        warnings,
        created_at: now_secs(),
        version: content_version(&map.items),
        converter: CONVERTER.to_string(),
        node_sub,
    };

    let io = |what: &str, e: std::io::Error| format!("writing {what} failed: {e}");
    let json = |what: &str, e: serde_json::Error| format!("serialising {what} failed: {e}");
    let staging = dir.with_extension("tmp");
    let _ = std::fs::remove_dir_all(&staging);
    private_dir_all(&staging).map_err(|e| io("staging", e))?;
    private_dir_all(&staging.join("pages")).map_err(|e| io("pages", e))?;
    private_write(staging.join("map.rbxl").as_path(), bytes).map_err(|e| io("rbxl", e))?;
    let signs = crate::sign_text::sign_rows(&map.items);
    private_write(
        staging.join("signs.json").as_path(),
        &serde_json::to_vec(&signs).map_err(|e| json("signs", e))?,
    )
    .map_err(|e| io("signs", e))?;
    private_write(
        staging.join("groups.json").as_path(),
        &serde_json::to_vec(&map.groups).map_err(|e| json("groups", e))?,
    )
    .map_err(|e| io("groups", e))?;
    if let Some(preview) = preview {
        private_write(staging.join("preview.png").as_path(), &preview).map_err(|e| io("preview", e))?;
    }
    write_pages(&staging.join("pages"), &meta.id, &map.items, &map.groups).map_err(|e| io("pages", e))?;
    private_write(
        staging.join("meta.json").as_path(),
        &serde_json::to_vec_pretty(&meta).map_err(|e| json("meta", e))?,
    )
    .map_err(|e| io("meta", e))?;
    Ok((meta, staging))
}

/// Only these ids can become a directory under `maps/`, so an imported
/// `meta.json` can never point an upload outside the data directory.
pub(crate) fn safe_map_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

/// Stable-sort rows by how far their position is from `origin` (the map's
/// spawn), nearest first. The loader consumes rows in page order, so this is
/// what makes the spawn area appear before the rest of a big map. Rows without
/// a CFrame keep their place at the end.
fn order_near_origin(items: &mut [Value], origin: [f64; 3]) {
    let distance = |row: &Value| -> f64 {
        let Some(cf) = row.get(2).and_then(Value::as_array) else {
            return f64::INFINITY;
        };
        let number = |i: usize| cf.get(i).and_then(Value::as_f64);
        let (Some(x), Some(y), Some(z)) = (number(0), number(1), number(2)) else {
            return f64::INFINITY;
        };
        let delta = [origin[0] - x, origin[1] - y, origin[2] - z];
        let half = |axis: usize| -> f64 {
            row.get(3)
                .and_then(Value::as_array)
                .and_then(|size| size.get(axis))
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                / 2.0
        };
        let mut squared = 0.0;
        for axis in 0..3 {
            // The rotation's `axis` column, so a rotated part is measured in
            // its own axes rather than by its centre.
            let column = [number(3 + axis), number(6 + axis), number(9 + axis)];
            let (Some(cx), Some(cy), Some(cz)) = (column[0], column[1], column[2]) else {
                return f64::INFINITY;
            };
            let local = delta[0] * cx + delta[1] * cy + delta[2] * cz;
            let outside = (local.abs() - half(axis)).max(0.0);
            squared += outside * outside;
        }
        squared
    };
    items.sort_by(|a, b| distance(a).total_cmp(&distance(b)));
}

/// Write `items` as pages of [`PAGE`] lean rows, each a complete `/v1/batch`
/// reply, in parallel.
/// Total bytes in a directory tree. Missing paths count as zero; unreadable
/// entries are skipped, so a permission oddity never breaks an upload.
/// Create a directory tree with 0700 permissions on Unix. Map folders hold
/// bearer tokens in `meta.json`, so they must never be world-readable.
pub(crate) fn private_dir_all(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(path)
    }
}

/// Create one directory with 0700 permissions on Unix.
pub(crate) fn private_dir(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700);
        builder.create(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir(path)
    }
}

/// Open a file for writing with 0600 permissions on Unix. Used for streaming
/// archive entries as well as whole-file writes.
pub(crate) fn private_file(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        Ok(file)
    }
    #[cfg(not(unix))]
    {
        std::fs::File::create(path)
    }
}

/// Write a file with 0600 permissions on Unix, including when it already
/// exists (a replaced map's old `meta.json` may have been created elsewhere).
pub(crate) fn private_write(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = private_file(path)?;
    file.write_all(data)
}

static CACHE_TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

/// Store a validated asset-cache entry only when no validated entry is there
/// yet. Cache keys come from content hashes and Roblox asset ids, so a second
/// writer has the same bytes; it must never replace another session's entry
/// blindly. The temporary file is a sibling of the destination and the final
/// step is an atomic link (Unix) or a rename (Windows), so a child killed
/// mid-write leaves no truncated cache entry behind. Returns `true` only when
/// this call created the entry.
pub(crate) async fn write_cache_if_absent(path: &Path, bytes: &[u8]) -> std::io::Result<bool> {
    if path.exists() {
        return Ok(false);
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    private_dir_all(parent)?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("asset-cache");
    let temp = parent.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        CACHE_TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let created = async {
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&temp).await?;
        {
            use tokio::io::AsyncWriteExt;
            file.write_all(bytes).await?;
            file.flush().await?;
        }
        drop(file);
        #[cfg(unix)]
        {
            match std::fs::hard_link(&temp, path) {
                Ok(()) => Ok(true),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
                Err(error) => Err(error),
            }
        }
        #[cfg(not(unix))]
        {
            if path.exists() {
                Ok(false)
            } else {
                tokio::fs::rename(&temp, path).await.map(|()| true)
            }
        }
    }
    .await;
    let _ = tokio::fs::remove_file(&temp).await;
    created
}

/// Make union cache repairs visible in diagnostics. A corrupt cache entry is
/// deliberately preserved, so the same asset is refetched on every conversion;
/// a count and the first id surface that repeated work. The message carries no
/// path, URL, key or child error text.
fn note_union_cache_refetch(
    map_id: &str,
    issue_counts: &mut std::collections::BTreeMap<String, usize>,
    report: &crate::union_assets::Report,
) {
    if report.cache_refetched == 0 {
        return;
    }
    let first = report.cache_refetch_id.as_deref().unwrap_or("");
    eprintln!(
        "map {map_id}: {} union asset(s) had an invalid cache entry and were refetched; \
         entries left untouched (first: {first})",
        report.cache_refetched
    );
    issue_counts.insert("union_cache_refetched".into(), report.cache_refetched);
}

pub(crate) fn dir_size(path: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        total += if meta.is_dir() {
            dir_size(&entry.path())
        } else {
            meta.len()
        };
    }
    total
}

fn write_pages(dir: &Path, id: &str, items: &[Value], groups: &[Value]) -> std::io::Result<()> {
    let total = items.len();
    items.par_chunks(PAGE).enumerate().try_for_each(|(n, rows)| {
        let mut rows = rows.to_vec();
        rows.iter_mut().for_each(lean_row);
        let reply = batch_reply(id, n * PAGE, total, rows, groups);
        private_write(dir.join(format!("{n}.json")).as_path(), &serde_json::to_vec(&reply)?)
    })
}

/// Give a map stored before pages its pages and `signs.json`, from its
/// `records.json` (which is left as it was).
fn pages_from_records(dir: &Path, id: &str, total: usize) -> Result<(), String> {
    let read = |name: &str| -> Result<Vec<Value>, String> {
        match std::fs::read(dir.join(name)) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("{name}: {e}")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && name == "groups.json" => Ok(Vec::new()),
            Err(e) => Err(format!("{name}: {e}")),
        }
    };
    let items = read("records.json")?;
    if items.len() != total {
        return Err(format!("records.json has {} rows, meta.json says {total}", items.len()));
    }
    let groups = read("groups.json")?;
    let signs = crate::sign_text::sign_rows(&items);
    private_write(
        dir.join("signs.json").as_path(),
        &serde_json::to_vec(&signs).map_err(|e| e.to_string())?,
    )
    .map_err(|e| format!("signs.json: {e}"))?;
    let staging = dir.join("pages.tmp");
    let _ = std::fs::remove_dir_all(&staging);
    private_dir_all(&staging).map_err(|e| format!("pages: {e}"))?;
    write_pages(&staging, id, &items, &groups).map_err(|e| format!("pages: {e}"))?;
    std::fs::rename(&staging, dir.join("pages")).map_err(|e| format!("pages: {e}"))
}

/// A `/v1/batch` reply: `{schema, id, start, next, done, items, groups}`, where
/// `groups` holds the Model/Folder groups the rows sit in (see
/// [`page_groups`]).
pub fn batch_reply(id: &str, start: usize, total: usize, items: Vec<Value>, groups: &[Value]) -> Value {
    let next = start + items.len();
    let groups = page_groups(groups, &items);
    json!({
        "schema": 1,
        "id": id,
        "start": start,
        "next": next,
        "done": next == total,
        "items": items,
        "groups": groups,
    })
}

/// The groups a page's items sit in, plus all their enclosing groups, as
/// `[id, Name, ClassName, ParentId]` with parents first. Each page is
/// self-contained, so a retried or resumed page still has what it needs.
pub fn page_groups(groups: &[Value], items: &[Value]) -> Vec<Value> {
    let parent_of = |id: usize| groups.get(id - 1).and_then(|g| g[2].as_u64()).unwrap_or(0) as usize;
    let mut needed = std::collections::BTreeSet::new();
    for item in items {
        let mut id = item.get(15).and_then(Value::as_u64).unwrap_or(0) as usize;
        // Ids point at earlier groups only, so this walk always terminates.
        while id != 0 && id <= groups.len() && needed.insert(id) {
            id = parent_of(id);
        }
    }
    // Ascending ids = parents before children (the converter assigns them so).
    needed
        .into_iter()
        .map(|id| {
            let g = &groups[id - 1];
            json!([id, g[0], g[1], g[2]])
        })
        .collect()
}

/// A stored page's envelope, borrowed from its file buffer. Row bytes are kept
/// as `RawValue` slices: parsing them into `Value` trees is the expensive part
/// of a multi-page reply, and for `v=2` they are sent on unchanged.
#[derive(Deserialize)]
struct RawPage<'a> {
    schema: u8,
    #[serde(borrow)]
    id: &'a str,
    start: usize,
    next: usize,
    done: bool,
    #[serde(borrow)]
    items: Vec<&'a RawValue>,
    #[serde(borrow, rename = "groups")]
    _groups: Vec<&'a RawValue>,
}

/// Field order matches serde_json's default (`BTreeMap`) key order of the
/// `json!` object in `batch_reply`, so the emitted bytes are identical.
#[derive(Serialize)]
struct RawBatchReply<'a> {
    done: bool,
    groups: Vec<Value>,
    id: &'a str,
    items: Vec<&'a RawValue>,
    next: usize,
    schema: u8,
    start: usize,
}

/// Read only a row's 16th field (its group id). Every other field is skipped
/// without building a `Value` tree. `Option<Value>` + `as_u64` mirrors
/// `page_groups`, which ignores floats and missing fields alike.
///
/// A seq visitor (rather than a fixed 16-field tuple struct) is essential:
/// lean rows keep a non-empty SurfaceGui at index 16, and a tuple struct
/// rejects the 17th element with "trailing characters", pushing every
/// sign-bearing map onto the slow `Value` path.
struct RowGroup(usize);

impl<'de> Deserialize<'de> for RowGroup {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_seq(RowGroupVisitor)
    }
}

struct RowGroupVisitor;

impl<'de> serde::de::Visitor<'de> for RowGroupVisitor {
    type Value = RowGroup;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a stored row array")
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::SeqAccess<'de>,
    {
        let mut group = 0usize;
        for i in 0..16 {
            if i == 15 {
                let field: Option<Value> = match seq.next_element()? {
                    Some(field) => field,
                    None => break,
                };
                group = field.and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            } else if seq.next_element::<IgnoredAny>()?.is_none() {
                break;
            }
        }
        // Drain any remaining fields (e.g. a non-empty SurfaceGui at index 16)
        // so a longer lean row still deserializes and keeps the fast path.
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(RowGroup(group))
    }
}

fn raw_row_group(row: &RawValue) -> Result<usize, serde_json::Error> {
    Ok(serde_json::from_str::<RowGroup>(row.get())?.0)
}

/// `page_groups` for rows whose only parsed field was their group id.
fn page_groups_from_ids(groups: &[Value], ids: &[usize]) -> Vec<Value> {
    let parent_of = |id: usize| groups.get(id - 1).and_then(|g| g[2].as_u64()).unwrap_or(0) as usize;
    let mut needed = std::collections::BTreeSet::new();
    for &id in ids {
        let mut id = id;
        while id != 0 && id <= groups.len() && needed.insert(id) {
            id = parent_of(id);
        }
    }
    needed
        .into_iter()
        .map(|id| {
            let g = &groups[id - 1];
            json!([id, g[0], g[1], g[2]])
        })
        .collect()
}

/// Join `want` lean rows starting at `start` from stored pages without turning
/// every row into a `Value`. `Ok(None)` means a page does not match the strict
/// stored format; the caller then falls back to the original `Value` path, so
/// anything unusual that the old code could serve is still served.
fn raw_multi_page(
    dir: &Path,
    id: &str,
    start: usize,
    want: usize,
    total: usize,
    groups: &[Value],
) -> std::io::Result<Option<Vec<u8>>> {
    let first = start / PAGE;
    let offset = start % PAGE;
    let pages_needed = offset.saturating_add(want).div_ceil(PAGE);
    if pages_needed == 0 {
        return Ok(None);
    }
    let mut buffers = Vec::with_capacity(pages_needed);
    for n in 0..pages_needed {
        buffers.push(std::fs::read(dir.join(format!("{}.json", first + n)))?);
    }
    let mut items: Vec<&RawValue> = Vec::with_capacity(want);
    let mut ids: Vec<usize> = Vec::with_capacity(want);
    for (n, bytes) in buffers.iter().enumerate() {
        let page: RawPage<'_> = match serde_json::from_slice(bytes) {
            Ok(page) => page,
            Err(_) => return Ok(None),
        };
        let page_no = first + n;
        let page_start = page_no * PAGE;
        if page.schema != 1
            || page.id != id
            || page.start != page_start
            || page.next != page_start + page.items.len()
            || page.done != (page.next == total)
        {
            return Ok(None);
        }
        let begin = if n == 0 { offset.min(page.items.len()) } else { 0 };
        let take = (want - items.len()).min(page.items.len() - begin);
        if take == 0 {
            return Ok(None);
        }
        for row in &page.items[begin..begin + take] {
            match raw_row_group(row) {
                Ok(group) => ids.push(group),
                Err(_) => return Ok(None),
            }
            items.push(*row);
        }
    }
    if items.len() != want {
        return Ok(None);
    }
    let next = start + items.len();
    let reply = RawBatchReply {
        done: next == total,
        groups: page_groups_from_ids(groups, &ids),
        id,
        items,
        next,
        schema: 1,
        start,
    };
    serde_json::to_vec(&reply).map(Some).map_err(std::io::Error::other)
}

/// The surfaces nearly every part has. Shared, so deciding whether a row is
/// all smooth allocates nothing (it happens for every row of every page).
static ALL_SMOOTH: LazyLock<Value> =
    LazyLock::new(|| json!(["Smooth", "Smooth", "Smooth", "Smooth", "Smooth", "Smooth"]));

#[cfg(test)]
fn all_smooth() -> Value {
    ALL_SMOOTH.clone()
}

/// A row as newer scripts take it: surfaces `0` when all six are Smooth, and
/// trailing fields left out while they're defaults (lights `[]`, group `0`,
/// SurfaceGuis `[]`). About a fifth smaller.
pub fn lean_row(row: &mut Value) {
    let Some(fields) = row.as_array_mut() else { return };
    if fields.get(13) == Some(&*ALL_SMOOTH) {
        fields[13] = json!(0);
    }
    while fields.len() > 14 {
        let last = &fields[fields.len() - 1];
        let default = match fields.len() - 1 {
            15 => last == &json!(0),
            _ => last.as_array().is_some_and(Vec::is_empty),
        };
        if !default {
            break;
        }
        fields.pop();
    }
}

/// A lean row back in the full 17 fields that older scripts take.
pub fn full_row(row: &mut Value) {
    let Some(fields) = row.as_array_mut() else { return };
    if fields.get(13) == Some(&json!(0)) {
        fields[13] = ALL_SMOOTH.clone();
    }
    while fields.len() < 17 {
        fields.push(if fields.len() == 15 { json!(0) } else { json!([]) });
    }
}

/// Rewrites every fractional number as the shortest decimal that reads back
/// as the same 32-bit float (`0.30000001192092896` becomes `0.3`). Roblox
/// keeps positions, sizes and colours as 32-bit floats anyway, so nothing
/// changes in game, but pages get much smaller and faster to download and
/// decode.
fn compact_numbers(value: &mut Value) {
    match value {
        Value::Number(n) if n.is_f64() => {
            let x = n.as_f64().unwrap_or(0.0) as f32;
            if let Some(short) = x.to_string().parse::<f64>().ok().and_then(serde_json::Number::from_f64) {
                *n = short;
            }
        }
        Value::Array(items) => items.iter_mut().for_each(compact_numbers),
        Value::Object(fields) => fields.values_mut().for_each(compact_numbers),
        _ => {}
    }
}

/// The converter's content id (12 hex chars) for these bytes — must match the id
/// `rbx_map` assigns, so re-uploads collide with the stored map.
fn content_id(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(bytes);
    let d = h.finalize();
    let mut s = String::with_capacity(12);
    for b in d.iter().take(6) {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// 32-bit FNV-1a of the rows being served. Fits exactly in a Lua number and
/// changes whenever a re-conversion changes the geometry, even when the row
/// count is identical. 0 is reserved for maps stored before versioning.
fn content_version(items: &[Value]) -> u64 {
    let bytes = serde_json::to_vec(items).unwrap_or_default();
    let mut hash = 0x811c9dc5u32;
    for byte in bytes {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x01000193);
    }
    u64::from(if hash == 0 { 1 } else { hash })
}

/// A short hash of an explicit root path, so a file's other roots are maps of
/// their own.
fn root_id(root: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(root.as_bytes());
    let mut out = String::with_capacity(16);
    for b in digest.iter().take(8) {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// A fresh random bearer token (128 bits, hex).
fn new_token() -> String {
    let mut b = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut b);
    let mut s = String::with_capacity(32);
    for x in b {
        s.push_str(&format!("{x:02x}"));
    }
    s
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Read a file holding a JSON array.
async fn read_json_array(path: &std::path::Path) -> std::io::Result<Vec<Value>> {
    let bytes = tokio::fs::read(path).await?;
    serde_json::from_slice(&bytes)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// A sign table with no rows, still carrying the map id the addon uses to find
/// its sign folder after a restart.
fn empty_sign_table(id: &str) -> String {
    let mut out = String::from("{__mapid=");
    lua_obfuscate::lua_quote_into(&mut out, id);
    out.push_str(",}");
    out
}

/// Stream `signs.json` into its Lua table one row at a time.
///
/// Returns the table source and whether any usable row was baked in. The file
/// size is only a `reserve` hint, never a limit: rows are deserialised and
/// written out one at a time, so peak memory is the table itself plus one row,
/// not the whole file plus a parsed `Value` tree plus joined copies. A damaged
/// file is reported as `InvalidData` so the caller can degrade to no-text.
fn read_sign_table(path: &std::path::Path, id: &str) -> std::io::Result<(String, bool)> {
    struct Rows<'a> {
        out: &'a mut String,
        id: &'a str,
        count: usize,
    }

    impl<'de> serde::de::Visitor<'de> for Rows<'_> {
        type Value = usize;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an array of sign rows")
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            mut self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            // The obfuscator normally wraps at this width so pasting an addon
            // doesn't stall the editor. Signs are spliced in after obfuscation,
            // so wrap at row boundaries here instead.
            const SIGN_LINE_WIDTH: usize = 120;
            let mut line_start = 0;
            self.out.push_str("{__mapid=");
            lua_obfuscate::lua_quote_into(self.out, self.id);
            while let Some((n, row)) = seq.next_element::<(usize, Value)>()? {
                if usable_sign_row(&row) {
                    self.out.push(',');
                    self.out.push('[');
                    self.out.push_str(&n.to_string());
                    self.out.push_str("]=");
                    crate::sign_text::lua_into(self.out, &row);
                    self.count += 1;
                    if self.out.len() - line_start >= SIGN_LINE_WIDTH {
                        self.out.push('\n');
                        line_start = self.out.len();
                    }
                }
            }
            // Match the old builder's empty table exactly (`{__mapid=id,}`).
            if self.count == 0 {
                self.out.push(',');
            }
            self.out.push('}');
            Ok(self.count)
        }
    }

    let file = std::fs::File::open(path)?;
    let mut de = serde_json::Deserializer::from_reader(std::io::BufReader::new(file));
    let mut out = String::new();
    let hint = std::fs::metadata(path).map(|m| m.len() as usize).unwrap_or(0);
    out.reserve(hint);
    let count = de
        .deserialize_seq(Rows {
            out: &mut out,
            id,
            count: 0,
        })
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    de.end()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    Ok((out, count > 0))
}

/// Write the legacy `/v1/signs` reply row by row. The response is streamed to
/// a byte buffer instead of materialising every row as a `Value` first, so the
/// same large file costs one buffer here too.
fn write_signs_reply(path: &std::path::Path, id: &str) -> std::io::Result<Vec<u8>> {
    struct Reply<'a> {
        out: Vec<u8>,
        id: &'a str,
    }

    impl<'de, 'a> serde::de::Visitor<'de> for &mut Reply<'a> {
        type Value = ();

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an array of sign rows")
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
            self.out.extend_from_slice(b"{\"schema\":1,\"id\":");
            serde_json::to_writer(&mut self.out, self.id).map_err(<A::Error as serde::de::Error>::custom)?;
            self.out.extend_from_slice(b",\"signs\":[");
            let mut first = true;
            while let Some(row) = seq.next_element::<Value>()? {
                if !first {
                    self.out.push(b',');
                }
                first = false;
                serde_json::to_writer(&mut self.out, &row)
                    .map_err(<A::Error as serde::de::Error>::custom)?;
            }
            self.out.extend_from_slice(b"]}");
            Ok(())
        }
    }

    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(serde_json::to_vec(&json!({ "schema": 1, "id": id, "signs": [] }))?);
        }
        Err(e) => return Err(e),
    };
    let mut de = serde_json::Deserializer::from_reader(std::io::BufReader::new(file));
    let mut reply = Reply {
        out: Vec::new(),
        id,
    };
    let invalid = |e: serde_json::Error| std::io::Error::new(std::io::ErrorKind::InvalidData, e);
    de.deserialize_seq(&mut reply).map_err(invalid)?;
    de.end().map_err(invalid)?;
    Ok(reply.out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn union_cache_refetch_is_recorded_in_issue_counts() {
        let mut counts = std::collections::BTreeMap::new();
        let none = crate::union_assets::Report::default();
        note_union_cache_refetch("map1", &mut counts, &none);
        assert!(counts.is_empty());

        let report = crate::union_assets::Report {
            cache_refetched: 2,
            cache_refetch_id: Some("123".into()),
            ..Default::default()
        };
        note_union_cache_refetch("map1", &mut counts, &report);
        assert_eq!(counts.get("union_cache_refetched"), Some(&2));
    }

    #[tokio::test]
    async fn node_maps_are_scoped_by_their_owner_label_not_by_zero_ids() {
        let dir = scratch_dir("node-owner");
        let state = test_state(dir.clone());
        let xml = tiny_xml("Node");
        let (a, _) = state
            .add_node_map(xml.clone().into_bytes(), "aabbccddeeff00112233445566778899", &Progress::default())
            .await
            .unwrap();
        let (b, _) = state
            .add_node_map(xml.into_bytes(), "ffeeddccbbaa00112233445566778899", &Progress::default())
            .await
            .unwrap();
        assert_ne!(a.id, b.id, "identical files must not collide across node users");
        assert_eq!(a.node_sub.as_deref(), Some("aabbccddeeff00112233445566778899"));
        assert_eq!(b.node_sub.as_deref(), Some("ffeeddccbbaa00112233445566778899"));
        // guild_id/owner_id are 0 for both maps: only node_sub can separate them.
        assert!(state
            .check_existing_owner(&b, 0, 0, Some("aabbccddeeff00112233445566778899"))
            .await
            .is_err());
        assert!(state
            .check_existing_owner(&b, 0, 0, Some("ffeeddccbbaa00112233445566778899"))
            .await
            .is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn import_bundle_checks_ownership_and_drops_the_replaced_token() {
        let dir = scratch_dir("bundle-token");
        let state = test_state(dir.clone());
        let (original, _) = state
            .add_node_map(
                tiny_xml("Bundle").into_bytes(),
                "aabbccddeeff00112233445566778899",
                &Progress::default(),
            )
            .await
            .unwrap();
        let mut replacement = original.clone();
        replacement.token = "a-new-token".to_string();
        let staging = dir.join("maps").join(".import-test.tmp");
        private_dir_all(&staging).unwrap();
        private_write(
            staging.join("meta.json").as_path(),
            &serde_json::to_vec(&replacement).unwrap(),
        )
        .unwrap();
        // A different owner cannot install over the map even with a crafted id.
        assert!(state
            .import_bundle(
                &staging,
                replacement.clone(),
                Some("ffeeddccbbaa00112233445566778899"),
                false,
            )
            .await
            .is_err());
        assert_eq!(state.id_for_token(&original.token).await, Some(original.id.clone()));

        state
            .import_bundle(&staging, replacement, Some("aabbccddeeff00112233445566778899"), false)
            .await
            .unwrap();
        assert_eq!(state.id_for_token(&original.token).await, None);
        assert_eq!(state.id_for_token("a-new-token").await, Some(original.id));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn numbers_shrink_to_the_same_32_bit_floats() {
        let promoted = 0.3f32 as f64;
        let mut row = serde_json::json!(["Part", [promoted, 1.0, 7, -12.5], {"x": 0.1f32 as f64}, true]);
        compact_numbers(&mut row);
        assert_eq!(row.to_string(), r#"["Part",[0.3,1.0,7,-12.5],{"x":0.1},true]"#);
        assert_eq!(row[1][0].as_f64().unwrap() as f32, 0.3f32);
    }

    fn row(surfaces: Value, lights: Value, group: u64, guis: Value) -> Value {
        json!(["P", "Part", [0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1], [1, 1, 1], [1, 1, 1], "Plastic", 0, 0, true, true,
               "Block", false, [], surfaces, lights, group, guis])
    }

    #[test]
    fn lean_rows_leave_out_defaults_and_come_back_whole() {
        let studs = json!(["Studs", "Inlet", "Smooth", "Smooth", "Smooth", "Smooth"]);
        for (full, lean_len) in [
            (row(all_smooth(), json!([]), 0, json!([])), 14),
            (row(all_smooth(), json!([]), 3, json!([])), 16),
            (row(studs.clone(), json!([["PointLight"]]), 0, json!([])), 15),
            (row(studs, json!([]), 0, json!([["SurfaceGui"]])), 17),
        ] {
            let mut lean = full.clone();
            lean_row(&mut lean);
            assert_eq!(lean.as_array().unwrap().len(), lean_len, "{lean}");
            let mut back = lean.clone();
            full_row(&mut back);
            assert_eq!(back, full);
        }
        let mut plain = row(all_smooth(), json!([]), 0, json!([]));
        lean_row(&mut plain);
        assert_eq!(plain[13], json!(0));
        // Old 14-field rows stay as they are, apart from surfaces.
        let mut old = Value::Array(row(all_smooth(), json!([]), 0, json!([])).as_array().unwrap()[..14].to_vec());
        lean_row(&mut old);
        assert_eq!(old.as_array().unwrap().len(), 14);
    }

    fn test_state(data_dir: PathBuf) -> AppState {
        let config = crate::config::Config {
            discord_token: String::new(),
            public_base_url: "https://maps.example".into(),
            http_bind: String::new(),
            http_max_inflight: 8,
            data_dir: data_dir.clone(),
            asset_cache_dir: data_dir,
            allowed_ips: None,
            trusted_proxies: vec![],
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
            rate_limit_per_min: 0,
            roblox_api_key: std::env::var("TEST_ROBLOX_KEY").ok(),
            upload_proxy_url: None,
            upload_proxy_token: None,
            roblox_creator_group_id: None,
            terrain_colliders: Default::default(),
            terrain_pieces: Default::default(),
            terrain_textures: Default::default(),
            mesh_collision: Default::default(),
            light_boost: 1.0,
        };
        AppState::new(config, include_str!("../assets/HttpMapLoader.lua.in"))
    }

    fn test_state_with(data_dir: PathBuf, max_maps: usize, storage_max_bytes: u64) -> AppState {
        let mut state = test_state(data_dir);
        state.config.max_maps = max_maps;
        state.config.storage_max_bytes = storage_max_bytes;
        state
    }

    /// A complete sign row, as the converter writes it, with one TextLabel.
    fn sign_row(text: &str) -> Value {
        let mut row = vec![
            json!("SignBoard"),
            json!("Part"),
            json!([0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1]),
            json!([4, 1, 4]),
            json!([1, 1, 1]),
            json!("Plastic"),
        ];
        row.extend((6..16).map(|_| json!(null)));
        row.push(json!([[
            "SurfaceGui", "Front", "FixedSize", [800, 600], 50, 1, 1, false, 0, true,
            [["TextLabel", "Label", [0, 100, 0, 100], [0, 0, 0, 0], [0, 0], 0,
              [1, 1, 1], 0, [0, 0, 0], 1, 1, false, false,
              [text, [0, 0, 0], 14, false, false, "Center", "Center",
               ["Arial", "Regular", "Regular"], 0, [0, 0, 0], 1, false, 1],
              []]]
        ]]));
        Value::Array(row)
    }

    fn tiny_xml(name: &str) -> String {
        format!(
            r#"<roblox version="4"><Item class="Folder" referent="F"><Properties><string name="Name">Map</string></Properties><Item class="Part" referent="P"><Properties><string name="Name">{name}</string><CoordinateFrame name="CFrame"><X>0</X><Y>0</Y><Z>0</Z></CoordinateFrame><Vector3 name="size"><X>1</X><Y>1</Y><Z>1</Z></Vector3></Properties></Item></Item></roblox>"#
        )
    }

    fn scratch_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("scprp-map-bot-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// Fetch every page the way the addon does and check what it checks.
    async fn walk(state: &AppState, meta: &MapMeta, lean: bool) -> Vec<Value> {
        walk_limit(state, meta, PAGE, lean).await
    }

    async fn walk_limit(state: &AppState, meta: &MapMeta, limit: usize, lean: bool) -> Vec<Value> {
        let (mut start, mut rows) = (0, Vec::new());
        while start < meta.total {
            let page: Value =
                serde_json::from_slice(&state.page(meta, start, limit, lean).await.unwrap()).unwrap();
            let items = page["items"].as_array().unwrap();
            let next = page["next"].as_u64().unwrap() as usize;
            assert!((1..=limit.min(meta.total - start)).contains(&items.len()));
            assert_eq!((page["schema"].as_u64(), page["start"].as_u64()), (Some(1), Some(start as u64)));
            assert_eq!((page["id"].as_str(), next), (Some(meta.id.as_str()), start + items.len()));
            assert_eq!(page["done"].as_bool(), Some(next == meta.total));
            rows.extend(items.iter().cloned());
            start = next;
        }
        rows
    }

    #[tokio::test]
    async fn stored_pages_serve_like_before() {
        // 1200 parts (3 pages) in groups; part 700 is a sign, part 3 has studs.
        let mut parts = String::new();
        for n in 0..1200 {
            let inner = if n == 700 {
                r#"<Item class="SurfaceGui" referent="G"><Properties><string name="Name">Sign</string></Properties>
                   <Item class="TextLabel" referent="L"><Properties><string name="Text">EXIT</string></Properties></Item></Item>"#
            } else {
                ""
            };
            let studs = if n == 3 { r#"<token name="TopSurface">3</token>"# } else { "" };
            parts.push_str(&format!(
                r#"<Item class="Model" referent="M{n}"><Properties><string name="Name">Crate</string></Properties>
                   <Item class="Part" referent="P{n}"><Properties><string name="Name">P{n}</string>
                   <CoordinateFrame name="CFrame"><X>{x}</X><Y>0</Y><Z>0</Z></CoordinateFrame>
                   <Vector3 name="size"><X>1</X><Y>1</Y><Z>1</Z></Vector3>{studs}</Properties>{inner}</Item></Item>"#,
                x = n * 3
            ));
        }
        let xml = format!(r#"<roblox version="4"><Item class="Folder" referent="F"><Properties><string name="Name">Map</string></Properties>{parts}</Item></roblox>"#);

        let dir = scratch_dir("pages");
        let state = test_state(dir.clone());
        state.load_all().await.unwrap();
        let (meta, script) = state.add_map(xml.clone().into_bytes(), true, None, None, 0, 0, &Progress::default()).await.unwrap();
        assert_eq!(meta.total, 1200);
        assert_eq!(meta.signs, 1);
        // Sign text is baked into the addon at startup; no runtime fetch.
        assert!(script.contains("EXIT"));
        assert!(!script.contains("/v1/signs"));
        let signs = std::fs::read(dir.join("maps").join(&meta.id).join("signs.json")).unwrap();
        assert!(String::from_utf8_lossy(&signs).contains("EXIT"));
        let preview = state.preview(&meta).await.expect("a preview was written");
        assert!(preview.starts_with(&[137, 80, 78, 71]));
        let map_dir = dir.join("maps").join(&meta.id);
        assert_eq!(std::fs::read_dir(map_dir.join("pages")).unwrap().count(), 3);

        let lean = walk(&state, &meta, true).await;
        let full = walk(&state, &meta, false).await;
        assert_eq!(lean.len(), 1200);
        assert!(full.iter().all(|r| r.as_array().unwrap().len() == 17));
        // Four-page batches return exactly the same rows as one page at a time.
        assert_eq!(walk_limit(&state, &meta, MAX_BATCH, true).await, lean);
        assert_eq!(walk_limit(&state, &meta, MAX_BATCH, false).await, full);
        assert_eq!(lean[0][13], json!(0));
        assert_eq!(lean[0].as_array().unwrap().len(), 16); // group kept, no GUIs
        assert_eq!(full[3][13][0], json!("Studs"));
        for (mut a, b) in lean.iter().cloned().zip(&full) {
            full_row(&mut a);
            assert_eq!(&a, b);
        }
        assert_eq!(full[700][16][0][0], json!("Sign"));

        // A resumed load starting mid-page gets the rest of that page.
        let rest: Value = serde_json::from_slice(&state.page(&meta, 650, PAGE, true).await.unwrap()).unwrap();
        assert_eq!((rest["start"].as_u64(), rest["next"].as_u64()), (Some(650), Some(1000)));
        assert_eq!(rest["items"][0], lean[650]);
        assert_eq!(rest["groups"].as_array().unwrap().len(), 350 + 1); // each Crate, and Map

        // A batch starting mid-page spans the remaining pages.
        let rest: Value =
            serde_json::from_slice(&state.page(&meta, 650, MAX_BATCH, true).await.unwrap()).unwrap();
        assert_eq!(
            (rest["start"].as_u64(), rest["next"].as_u64(), rest["done"].as_bool()),
            (Some(650), Some(1200), Some(true))
        );
        assert_eq!(rest["items"].as_array().unwrap().len(), 550);
        assert_eq!(rest["items"][0], lean[650]);

        // An explicit root is a map of its own, with the same file.
        let (rooted, _) = state
            .add_map(xml.clone().into_bytes(), false, None, Some("Map".into()), 0, 0, &Progress::default())
            .await
            .unwrap();
        assert_eq!(rooted.name, "Map");
        assert_ne!(rooted.id, meta.id);
        let (rooted_again, _) = state
            .add_map(xml.clone().into_bytes(), false, None, Some("Map".into()), 0, 0, &Progress::default())
            .await
            .unwrap();
        assert_eq!(rooted_again.id, rooted.id);
        assert!(state
            .add_map(xml.clone().into_bytes(), false, None, Some("Nope".into()), 0, 0, &Progress::default())
            .await
            .is_err());
        assert!(state.revoke(&rooted.id).await.unwrap());

        // Re-uploading returns the same map; without sign text the script is
        // short (the loader still draws the GUI shapes with hidden labels).
        let (again, plain) = state.add_map(xml.clone().into_bytes(), false, None, None, 0, 0, &Progress::default()).await.unwrap();
        assert_eq!(again.token, meta.token);
        assert!(!plain.contains("EXIT"));
        assert!(plain.len() < script.len());

        // Stored by other code (the bot updated since): converted again, under
        // the same id and token, so scripts already handed out still work.
        state.maps.write().await.get_mut(&meta.id).unwrap().converter = "older".into();
        let (redone, _) = state.add_map(xml.into_bytes(), false, None, None, 0, 0, &Progress::default()).await.unwrap();
        assert_eq!((&redone.id, &redone.token, redone.converter.as_str()), (&meta.id, &meta.token, CONVERTER));
        assert_eq!(state.meta(&meta.id).await.unwrap().converter, CONVERTER);
        assert_eq!(std::fs::read_dir(map_dir.join("pages")).unwrap().count(), 3);

        // A map stored before pages (records.json only) gets pages at start.
        std::fs::remove_dir_all(map_dir.join("pages")).unwrap();
        std::fs::remove_file(map_dir.join("signs.json")).unwrap();
        std::fs::write(map_dir.join("records.json"), serde_json::to_vec(&full).unwrap()).unwrap();
        let restarted = test_state(dir.clone());
        restarted.load_all().await.unwrap();
        let meta = restarted.meta(&meta.id).await.unwrap();
        assert_eq!(walk(&restarted, &meta, true).await, lean);
        assert!(map_dir.join("signs.json").exists());

        // Over HTTP: compressed only for callers that accept it.
        let restarted = Arc::new(restarted);
        let app = crate::http::router(restarted.clone()).into_make_service_with_connect_info::<std::net::SocketAddr>();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        let get = |accept: &'static str| {
            let request = format!(
                "GET /v1/batch?id={}&start=0&limit=2000&v=2 HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {}\r\n{accept}Connection: close\r\n\r\n",
                meta.id, meta.token
            );
            tokio::task::spawn_blocking(move || {
                use std::io::{Read, Write};
                let mut s = std::net::TcpStream::connect(addr).unwrap();
                s.write_all(request.as_bytes()).unwrap();
                let mut out = Vec::new();
                s.read_to_end(&mut out).unwrap();
                out
            })
        };
        let gzipped = get("Accept-Encoding: gzip\r\n").await.unwrap();
        let plain = get("").await.unwrap();
        let head = |r: &[u8]| String::from_utf8_lossy(&r[..r.windows(4).position(|w| w == b"\r\n\r\n").unwrap()]).to_lowercase();
        assert!(head(&gzipped).starts_with("http/1.1 200") && head(&gzipped).contains("content-encoding: gzip"));
        assert!(head(&plain).starts_with("http/1.1 200") && !head(&plain).contains("content-encoding"));
        assert!(gzipped.len() * 4 < plain.len(), "{} vs {}", gzipped.len(), plain.len());

        assert!(restarted.revoke(&meta.id).await.unwrap());
        assert!(!map_dir.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn signs_route_serves_text_with_a_token_and_refuses_without_one() {
        use axum::body::{to_bytes, Body};
        use axum::http::{Method, Request, StatusCode};
        use tower::ServiceExt;

        const FIRST: &str = "FIRST-MAP-SIGN-TEXT-7b19c2";
        const SECOND: &str = "SECOND-MAP-SIGN-TEXT-3e6a04";

        let dir = scratch_dir("signs-route");
        let state = test_state(dir.clone());
        state.load_all().await.unwrap();
        let (first, _) = state
            .add_map(tiny_xml("First").into_bytes(), true, None, None, 0, 0, &Progress::default())
            .await
            .unwrap();
        let (second, _) = state
            .add_map(tiny_xml("Second").into_bytes(), true, None, None, 0, 0, &Progress::default())
            .await
            .unwrap();
        let first_signs = json!([[1, ["Board", FIRST]]]);
        std::fs::write(
            dir.join("maps").join(&first.id).join("signs.json"),
            serde_json::to_vec(&first_signs).unwrap(),
        )
        .unwrap();
        let second_signs = json!([[4, ["Board", SECOND]]]);
        std::fs::write(
            dir.join("maps").join(&second.id).join("signs.json"),
            serde_json::to_vec(&second_signs).unwrap(),
        )
        .unwrap();

        let app = crate::http::router(Arc::new(state));
        let get = |token: Option<&str>, id: &str| {
            let app = app.clone();
            let mut request = Request::builder()
                .method(Method::GET)
                .uri(format!("/v1/signs?id={id}"));
            if let Some(token) = token {
                request = request.header("Authorization", format!("Bearer {token}"));
            }
            let mut request = request.body(Body::empty()).unwrap();
            request.extensions_mut().insert(axum::extract::ConnectInfo(
                std::net::SocketAddr::from(([127, 0, 0, 1], 12345)),
            ));
            async move {
                let response = app.oneshot(request).await.unwrap();
                let status = response.status();
                let bytes = to_bytes(response.into_body(), 8 * 1024 * 1024).await.unwrap();
                (status, String::from_utf8_lossy(&bytes).into_owned())
            }
        };

        // The token's map gets its full sign text back.
        let (status, body) = get(Some(&first.token), &first.id).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let reply: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(reply["schema"], 1);
        assert_eq!(reply["id"], first.id);
        assert_eq!(reply["signs"], first_signs);
        assert!(body.contains(FIRST));
        assert!(!body.contains(SECOND));

        // No token, a bogus token, and another map's id are all refused.
        for (token, id) in [
            (None, first.id.as_str()),
            (Some("not-a-token"), first.id.as_str()),
            (Some(&first.token), second.id.as_str()),
        ] {
            let (status, body) = get(token, id).await;
            assert!(!status.is_success(), "{token:?} / {id}: {body}");
            assert!(!body.contains(FIRST), "sign text leaked: {body}");
            assert!(!body.contains(SECOND), "sign text leaked: {body}");
        }

        // A map stored before signs.json existed still replies with an empty
        // table instead of failing the addon's load.
        std::fs::remove_file(dir.join("maps").join(&second.id).join("signs.json")).unwrap();
        let (status, body) = get(Some(&second.token), &second.id).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["signs"], json!([]));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn template_builds_signs_at_startup_without_fetching_text() {
        let template = include_str!("../assets/HttpMapLoader.lua.in");
        assert!(template.contains("@@SIGNS@@"));
        assert!(template.contains("pairs(SIGNS)"));
        assert!(!template.contains("/v1/signs"));
        assert!(!template.contains("fetchSigns"));
    }

    #[tokio::test]
    async fn sign_text_is_baked_only_when_requested() {
        let dir = scratch_dir("signs-size");
        let state = test_state(dir.clone());
        state.load_all().await.unwrap();
        let (meta, _) = state
            .add_map(tiny_xml("Board").into_bytes(), true, None, None, 0, 0, &Progress::default())
            .await
            .unwrap();
        let text = "SIGN-TEXT-".repeat(20_000); // ~200 KB of text in one sign
        let signs = json!([[1, sign_row(&text)]]);
        std::fs::write(
            dir.join("maps").join(&meta.id).join("signs.json"),
            serde_json::to_vec(&signs).unwrap(),
        )
        .unwrap();

        let script = state.build_script(&meta, true).await.unwrap();
        assert!(script.contains(&text), "sign text was not embedded in the addon");
        assert!(!script.contains("/v1/signs"), "the addon still fetches signs");
        // With text removed, the addon stays short; the loader still draws the
        // GUI shapes from the full rows in the map pages.
        let plain = state.build_script(&meta, false).await.unwrap();
        assert!(!plain.contains(&text));
        assert!(plain.len() + 100_000 < script.len());

        // The endpoint still carries every byte of it, scoped to this map.
        let body = state.signs_reply(&meta).await.unwrap();
        let body = String::from_utf8(body).unwrap();
        assert!(body.contains(&text));
        let reply: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(reply["schema"], 1);
        assert_eq!(reply["id"], meta.id);
        assert_eq!(reply["signs"], signs);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn damaged_sign_data_degrades_instead_of_breaking_the_addon() {
        let dir = scratch_dir("signs-damaged");
        let state = test_state(dir.clone());
        state.load_all().await.unwrap();
        let (meta, _) = state
            .add_map(tiny_xml("Board").into_bytes(), true, None, None, 0, 0, &Progress::default())
            .await
            .unwrap();
        let path = dir.join("maps").join(&meta.id).join("signs.json");
        const MARKER: &str = "FRAGILE-SIGN-TEXT-9a1b2c";

        std::fs::write(&path, serde_json::to_vec(&json!([[1, sign_row(MARKER)]])).unwrap()).unwrap();
        assert!(state.build_script(&meta, true).await.unwrap().contains(MARKER));

        // Bad JSON: still a working addon, just without baked sign text.
        std::fs::write(&path, b"{ this is not json").unwrap();
        let script = state.build_script(&meta, true).await.unwrap();
        assert!(!script.contains(MARKER));
        assert!(script.len() > 1000, "the addon was not built");
        assert!(state.signs_reply(&meta).await.is_err(), "malformed JSON reply should fail");

        // Right JSON, wrong row shape: the malformed entry is filtered out.
        std::fs::write(&path, serde_json::to_vec(&json!([[1, ["Board"]]])).unwrap()).unwrap();
        assert!(!state.build_script(&meta, true).await.unwrap().contains(MARKER));

        // A stream that breaks after a usable row must not leave half the
        // signs baked in, and the legacy reply must fail rather than lie.
        let mut mixed = serde_json::to_vec(&json!([[1, sign_row(MARKER)]])).unwrap();
        mixed.pop(); // drop the array's closing bracket
        mixed.extend_from_slice(b",{\"not\":\"a row\"}]");
        std::fs::write(&path, &mixed).unwrap();
        let script = state.build_script(&meta, true).await.unwrap();
        assert!(!script.contains(MARKER), "partially parsed signs were baked");
        assert!(script.len() > 1000, "the addon was not built");
        // The legacy reply serves raw rows as before; only the addon builder
        // requires the `[row, row]` shape.
        assert!(state.signs_reply(&meta).await.is_ok());

        // A missing file is the normal case for maps stored before signs.
        std::fs::remove_file(&path).unwrap();
        assert!(!state.build_script(&meta, true).await.unwrap().contains(MARKER));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn loading_one_local_map_does_not_expose_the_others() {
        let dir = scratch_dir("load-one");
        let state = test_state(dir.clone());
        state.load_all().await.unwrap();
        let (first, _) = state
            .add_map(
                tiny_xml("First").into_bytes(),
                true,
                None,
                None,
                0,
                0,
                &Progress::default(),
            )
            .await
            .unwrap();
        let (second, _) = state
            .add_map(
                tiny_xml("Second").into_bytes(),
                true,
                None,
                None,
                0,
                0,
                &Progress::default(),
            )
            .await
            .unwrap();

        let selected = test_state(dir.clone());
        let loaded = selected.load_one(&first.id).await.unwrap().unwrap();
        assert_eq!(loaded.id, first.id);
        assert!(selected.meta(&second.id).await.is_none());
        assert_eq!(selected.id_for_token(&second.token).await, None);
        assert_eq!(walk(&selected, &loaded, true).await.len(), loaded.total);
        assert!(selected.load_one("../outside").await.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn local_reconversion_rebuilds_the_map_but_keeps_its_token() {
        let xml = tiny_xml("Local");
        let dir = scratch_dir("local-reconvert");
        let state = test_state(dir.clone());
        state.load_all().await.unwrap();
        let (first, _) = state
            .add_map(
                xml.clone().into_bytes(),
                true,
                None,
                None,
                0,
                0,
                &Progress::default(),
            )
            .await
            .unwrap();
        let map_dir = dir.join("maps").join(&first.id);
        std::fs::remove_dir_all(map_dir.join("pages")).unwrap();

        // A local run always rebuilds, so adding/fixing a Roblox key takes
        // effect without deleting the map or changing its bearer token.
        let (again, script) = state
            .add_local_map(xml.into_bytes(), None, &Progress::default())
            .await
            .unwrap();
        assert_eq!(again.id, first.id);
        assert_eq!(again.token, first.token);
        assert!(map_dir.join("pages").is_dir());
        assert_eq!(walk(&state, &again, true).await.len(), again.total);
        assert!(script.contains(&again.token));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A complete map folder on disk: pages, groups and the metadata a
    /// reconversion's staging folder carries. Rows are tagged so a reader can
    /// tell which version a reply came from.
    fn write_swap_map(dir: &Path, id: &str, total: usize, tag: &str) {
        private_dir_all(&dir.join("pages")).unwrap();
        let groups = vec![json!(["Map", "Folder", 0])];
        let items: Vec<Value> = (0..total)
            .map(|i| {
                let mut r = row(all_smooth(), json!([]), 0, json!([]));
                r[0] = json!(format!("{tag}-{i}"));
                r
            })
            .collect();
        write_pages(&dir.join("pages"), id, &items, &groups).unwrap();
        private_write(&dir.join("groups.json"), &serde_json::to_vec(&groups).unwrap()).unwrap();
        private_write(&dir.join("signs.json"), &serde_json::to_vec(&json!([])).unwrap()).unwrap();
        private_write(
            &dir.join("meta.json"),
            &serde_json::to_vec(&page_test_meta(id, total)).unwrap(),
        )
        .unwrap();
    }

    /// A reader racing a reconversion must get a whole old map or a whole new
    /// one. A missing page would be a 500 in `/v1/batch`; a new page paired
    /// with the old `total` would make `done`/`next` disagree with the marker.
    #[tokio::test]
    async fn reconversion_swap_never_serves_a_missing_or_mixed_page() {
        const ID: &str = "swapconcurrent01";
        const OLD: usize = 1200;
        const NEW: usize = 2600;
        let dir = scratch_dir("swap-concurrent");
        let state = Arc::new(test_state(dir.clone()));
        state.load_all().await.unwrap();

        let maps = dir.join("maps");
        let live = maps.join(ID);
        let staging = maps.join(format!("{ID}.tmp"));
        write_swap_map(&live, ID, OLD, "OLD");
        write_swap_map(&staging, ID, NEW, "NEW");
        let old_meta = page_test_meta(ID, OLD);
        let new_meta = page_test_meta(ID, NEW);
        let old_size = dir_size(&live);
        state.maps.write().await.insert(ID.into(), old_meta.clone());
        state.tokens.write().await.insert(old_meta.token.clone(), ID.into());
        *state.storage_bytes.write().await = old_size;

        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let old_seen = Arc::new(AtomicUsize::new(0));
        let new_seen = Arc::new(AtomicUsize::new(0));
        let reader_state = state.clone();
        let reader_meta = old_meta.clone();
        let reader_stop = stop.clone();
        let reader_old = old_seen.clone();
        let reader_new = new_seen.clone();
        let reader = tokio::spawn(async move {
            loop {
                if reader_stop.load(Ordering::Relaxed) {
                    break;
                }
                let bytes = reader_state
                    .page(&reader_meta, 1000, PAGE, true)
                    .await
                    .expect("a page read during the swap must not fail");
                let reply: Value = serde_json::from_slice(&bytes).unwrap();
                let next = reply["next"].as_u64().unwrap() as usize;
                let done = reply["done"].as_bool().unwrap();
                let items = reply["items"].as_array().unwrap();
                let tag = items[0][0].as_str().unwrap();
                if tag.starts_with("OLD") {
                    assert_eq!((next, done, items.len()), (OLD, true, 200), "mixed old reply");
                    reader_old.fetch_add(1, Ordering::Relaxed);
                } else if tag.starts_with("NEW") {
                    assert_eq!((next, done, items.len()), (1500, false, 500), "mixed new reply");
                    reader_new.fetch_add(1, Ordering::Relaxed);
                } else {
                    panic!("unexpected row {tag}");
                }
                tokio::task::yield_now().await;
            }
        });

        // Let the reader establish the old version before the swap, then make
        // sure it also gets at least one reply from the new one afterwards.
        for _ in 0..10_000 {
            if old_seen.load(Ordering::Relaxed) > 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(old_seen.load(Ordering::Relaxed) > 0, "reader never saw the old map");
        // The staging folder is renamed away by the install, so size it first.
        let new_size = dir_size(&staging);
        state
            .install_converted(&staging, &new_meta, None, old_size, new_size, old_size)
            .await
            .unwrap();
        for _ in 0..10_000 {
            if new_seen.load(Ordering::Relaxed) > 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(new_seen.load(Ordering::Relaxed) > 0, "reader never saw the new map");
        stop.store(true, Ordering::Relaxed);
        reader.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// If the second rename fails, the first one is undone and the old map,
    /// its token and its metadata are exactly as they were.
    #[tokio::test]
    async fn reconversion_swap_rolls_back_when_installation_fails() {
        const ID: &str = "swaprollback0001";
        let dir = scratch_dir("swap-rollback");
        let state = test_state(dir.clone());
        state.load_all().await.unwrap();
        let maps = dir.join("maps");
        let live = maps.join(ID);
        write_swap_map(&live, ID, 1200, "OLD");
        let old_meta = page_test_meta(ID, 1200);
        state.maps.write().await.insert(ID.into(), old_meta.clone());
        state.tokens.write().await.insert(old_meta.token.clone(), ID.into());
        let old_size = dir_size(&live);

        // A staging folder that disappeared after `finish()`: renaming it into
        // place fails, after the live folder was moved to its backup.
        let missing = maps.join(format!("{ID}.tmp"));
        assert!(!missing.exists());
        let err = state
            .install_converted(&missing, &page_test_meta(ID, 2600), Some(old_meta.token.clone()), old_size, 100, old_size)
            .await
            .unwrap_err();
        assert!(err.contains("could not install map"), "{err}");
        assert!(live.join("pages").is_dir(), "old pages were not restored");
        assert_eq!(state.meta(ID).await.unwrap().total, 1200);
        assert_eq!(state.id_for_token(&old_meta.token).await, Some(ID.to_string()));
        assert_eq!(std::fs::read_dir(&maps).unwrap().count(), 1, "a backup was left behind");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rotating_a_token_keeps_the_map_and_invalidates_the_old_script() {
        let xml = r#"<roblox version="4"><Item class="Folder" referent="F"><Properties><string name="Name">Map</string></Properties><Item class="Model" referent="M"><Properties><string name="Name">Crate</string></Properties><Item class="Part" referent="P"><Properties><string name="Name">P</string><CoordinateFrame name="CFrame"><X>0</X><Y>0</Y><Z>0</Z></CoordinateFrame><Vector3 name="size"><X>1</X><Y>1</Y><Z>1</Z></Vector3></Properties></Item></Item></Item></roblox>"#;
        let dir = scratch_dir("rotate");
        let state = test_state(dir.clone());
        state.load_all().await.unwrap();
        let (meta, script) = state
            .add_map(xml.as_bytes().to_vec(), true, None, None, 0, 0, &Progress::default())
            .await
            .unwrap();
        let old_token = meta.token.clone();
        assert!(script.contains(&old_token));

        let (rotated, new_script) = state
            .rotate(&meta.id, true, 0, 0, true)
            .await
            .unwrap()
            .expect("map exists");
        assert_ne!(rotated.token, old_token);
        assert!(new_script.contains(&rotated.token));
        assert!(!new_script.contains(&old_token));
        assert_eq!(state.id_for_token(&old_token).await, None);
        assert_eq!(state.id_for_token(&rotated.token).await, Some(meta.id.clone()));
        assert_eq!(state.meta(&meta.id).await.unwrap().token, rotated.token);

        // The rotated token and map survive a restart.
        let restarted = test_state(dir.clone());
        restarted.load_all().await.unwrap();
        let loaded = restarted.meta(&meta.id).await.unwrap();
        assert_eq!(loaded.token, rotated.token);
        assert_eq!(restarted.id_for_token(&old_token).await, None);
        assert_eq!(restarted.id_for_token(&rotated.token).await, Some(meta.id.clone()));
        assert_eq!(walk(&restarted, &loaded, true).await.len(), meta.total);

        // Unknown ids are a no-op.
        assert!(state.rotate("does-not-exist", true, 0, 0, true).await.unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn queue_gate_bounds_waiters() {
        let gate = QueueGate::new(1);
        let first = gate.enter().expect("first waiter");
        assert_eq!(first.position(), 1);
        assert!(gate.enter().is_err());
        drop(first);
        let second = gate.enter().expect("slot freed");
        assert_eq!(second.position(), 1);
        drop(second);

        let unlimited = QueueGate::new(0);
        let tickets: Vec<_> = (0..100).map(|_| unlimited.enter().unwrap()).collect();
        assert_eq!(tickets.last().unwrap().position(), 100);
    }

    #[tokio::test]
    async fn rate_limiter_bursts_then_separates_callers() {
        let dir = scratch_dir("rate");
        let mut state = test_state(dir.clone());
        state.config.rate_limit_per_min = 2;
        let ip = "128.116.1.1".parse().unwrap();
        assert!(state.allow_request(ip).await);
        assert!(state.allow_request(ip).await);
        assert!(!state.allow_request(ip).await);
        // A different caller has its own bucket.
        assert!(state.allow_request("128.116.1.2".parse().unwrap()).await);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn storage_limits_reject_new_maps_and_recover_after_revoke() {
        // Map count: one at a time, and a revoke frees the slot.
        let dir = scratch_dir("caps-maps");
        let state = test_state_with(dir.clone(), 1, 0);
        state.load_all().await.unwrap();
        let (meta_a, _) = state
            .add_map(tiny_xml("A").into_bytes(), true, None, None, 0, 0, &Progress::default())
            .await
            .unwrap();
        let err = state
            .add_map(tiny_xml("B").into_bytes(), true, None, None, 0, 0, &Progress::default())
            .await
            .unwrap_err();
        assert!(err.contains("map limit"), "{err}");
        assert_eq!(state.all_meta_for(0, 0, true).await.len(), 1);
        assert!(state.revoke(&meta_a.id).await.unwrap());
        let (meta_b, _) = state
            .add_map(tiny_xml("B").into_bytes(), true, None, None, 0, 0, &Progress::default())
            .await
            .unwrap();
        assert_eq!(state.all_meta_for(0, 0, true).await.len(), 1);
        assert!(state.meta(&meta_b.id).await.is_some());

        // Byte cap: a new map that cannot fit is removed again, and raising the
        // cap lets the same upload through.
        let dir2 = scratch_dir("caps-bytes");
        let mut state2 = test_state_with(dir2.clone(), 0, 1);
        state2.load_all().await.unwrap();
        let err = state2
            .add_map(tiny_xml("C").into_bytes(), true, None, None, 0, 0, &Progress::default())
            .await
            .unwrap_err();
        assert!(err.contains("storage limit"), "{err}");
        assert!(state2.all_meta_for(0, 0, true).await.is_empty());
        assert_eq!(state2.storage_bytes_for(0, 0, true).await, 0);
        assert_eq!(std::fs::read_dir(dir2.join("maps")).unwrap().count(), 0);
        state2.config.storage_max_bytes = 10 * 1024 * 1024;
        let (meta_c, _) = state2
            .add_map(tiny_xml("C").into_bytes(), true, None, None, 0, 0, &Progress::default())
            .await
            .unwrap();
        assert!(state2.storage_bytes_for(0, 0, true).await > 0);
        assert_eq!(state2.all_meta_for(0, 0, true).await.len(), 1);

        // A restart recomputes the same usage from disk.
        let restarted = test_state(dir2.clone());
        restarted.load_all().await.unwrap();
        assert_eq!(restarted.storage_bytes_for(0, 0, true).await, state2.storage_bytes_for(0, 0, true).await);
        assert!(restarted.meta(&meta_c.id).await.is_some());

        // Revoking frees the bytes again.
        assert!(restarted.revoke(&meta_c.id).await.unwrap());
        assert_eq!(restarted.storage_bytes_for(0, 0, true).await, 0);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[tokio::test]
    async fn guild_quotas_are_separate_and_recover() {
        let dir = scratch_dir("guild-quotas");
        let mut state = test_state_with(dir.clone(), 0, 0);
        state.load_all().await.unwrap();
        state.config.guild_max_maps = 1;
        let (a, _) = state
            .add_map(tiny_xml("Q1").into_bytes(), true, None, None, 100, 7, &Progress::default())
            .await
            .unwrap();
        let err = state
            .add_map(tiny_xml("Q2").into_bytes(), true, None, None, 100, 7, &Progress::default())
            .await
            .unwrap_err();
        assert!(err.contains("server's map limit"), "{err}");
        // Another guild is unaffected.
        let (_b, _) = state
            .add_map(tiny_xml("Q2").into_bytes(), true, None, None, 200, 7, &Progress::default())
            .await
            .unwrap();
        assert_eq!(state.guild_map_count(100).await, 1);
        assert_eq!(state.guild_map_count(200).await, 1);

        // Replacing the existing map is allowed at the limit.
        state.maps.write().await.get_mut(&a.id).unwrap().converter = "older".into();
        let (again, _) = state
            .add_map(tiny_xml("Q1").into_bytes(), true, None, None, 100, 7, &Progress::default())
            .await
            .unwrap();
        assert_eq!(again.id, a.id);

        // Revoking frees the slot.
        assert!(state.revoke(&a.id).await.unwrap());
        let (_c, _) = state
            .add_map(tiny_xml("Q3").into_bytes(), true, None, None, 100, 7, &Progress::default())
            .await
            .unwrap();
        assert_eq!(state.guild_map_count(100).await, 1);

        // Guild byte cap: a new map that doesn't fit is removed.
        let dir2 = scratch_dir("guild-quota-bytes");
        let mut state2 = test_state_with(dir2.clone(), 0, 0);
        state2.load_all().await.unwrap();
        state2.config.guild_storage_max_bytes = 1;
        let err = state2
            .add_map(tiny_xml("Q4").into_bytes(), true, None, None, 100, 7, &Progress::default())
            .await
            .unwrap_err();
        assert!(err.contains("server's storage limit"), "{err}");
        assert_eq!(state2.guild_map_count(100).await, 0);
        assert_eq!(state2.guild_bytes(100).await, 0);
        assert_eq!(std::fs::read_dir(dir2.join("maps")).unwrap().count(), 0);
        state2.config.guild_storage_max_bytes = 10 * 1024 * 1024;
        let (_d, _) = state2
            .add_map(tiny_xml("Q4").into_bytes(), true, None, None, 100, 7, &Progress::default())
            .await
            .unwrap();
        assert!(state2.guild_bytes(100).await > 0);
        assert_eq!(state2.guild_map_count(100).await, 1);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[tokio::test]
    async fn user_map_cap_is_per_owner_and_opt_in() {
        let dir = scratch_dir("user-cap");
        let mut state = test_state_with(dir.clone(), 0, 0);
        state.load_all().await.unwrap();
        state.config.user_max_maps = 1;
        let (a, _) = state
            .add_map(tiny_xml("U1").into_bytes(), true, None, None, 7, 100, &Progress::default())
            .await
            .unwrap();
        let err = state
            .add_map(tiny_xml("U2").into_bytes(), true, None, None, 7, 100, &Progress::default())
            .await
            .unwrap_err();
        assert!(err.contains("your map limit"), "{err}");
        // Another owner, and the same owner in another guild, are unaffected.
        state
            .add_map(tiny_xml("U2").into_bytes(), true, None, None, 7, 200, &Progress::default())
            .await
            .unwrap();
        state
            .add_map(tiny_xml("U1b").into_bytes(), true, None, None, 8, 100, &Progress::default())
            .await
            .unwrap();
        // Unowned maps are not capped: two in the same guild despite the cap of 1.
        state
            .add_map(tiny_xml("U0").into_bytes(), true, None, None, 7, 0, &Progress::default())
            .await
            .unwrap();
        state
            .add_map(tiny_xml("U0b").into_bytes(), true, None, None, 7, 0, &Progress::default())
            .await
            .unwrap();
        // Replacing an existing map is allowed at the cap.
        state.maps.write().await.get_mut(&a.id).unwrap().converter = "older".into();
        state
            .add_map(tiny_xml("U1").into_bytes(), true, None, None, 7, 100, &Progress::default())
            .await
            .unwrap();
        // Revoking frees the slot.
        assert!(state.revoke(&a.id).await.unwrap());
        state
            .add_map(tiny_xml("U3").into_bytes(), true, None, None, 7, 100, &Progress::default())
            .await
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn script_for_rebuilds_and_map_bytes_counts() {
        let dir = scratch_dir("script-for");
        let state = test_state_with(dir.clone(), 0, 0);
        state.load_all().await.unwrap();
        let (meta, _) = state
            .add_map(tiny_xml("S").into_bytes(), true, None, None, 0, 0, &Progress::default())
            .await
            .unwrap();
        let script = state.script_for(&meta.id, true, 0, 0, true).await.unwrap().expect("known");
        assert!(script.contains(&meta.token));
        assert!(state.script_for("nope", true, 0, 0, true).await.unwrap().is_none());
        assert!(state.map_bytes(&meta.id).await > 0);
        assert_eq!(state.map_bytes("nope").await, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn map_ownership_is_enforced() {
        let dir = scratch_dir("ownership");
        let state = test_state_with(dir.clone(), 0, 0);
        state.load_all().await.unwrap();
        let (owned, _) = state
            .add_map(tiny_xml("O").into_bytes(), true, None, None, 100, 7, &Progress::default())
            .await
            .unwrap();
        assert!(owned.can_manage(100, 7, false));
        assert!(owned.can_manage(100, 7, true));
        assert!(!owned.can_manage(100, 8, false));
        // An admin cannot take another user's map either.
        assert!(!owned.can_manage(100, 8, true));
        // Nor can the owner reach it from another guild.
        assert!(!owned.can_manage(200, 7, false));

        // Another user re-uploading the same bytes cannot get the script.
        let err = state
            .add_map(tiny_xml("O").into_bytes(), true, None, None, 100, 8, &Progress::default())
            .await
            .unwrap_err();
        assert!(err.contains("another user"), "{err}");
        assert!(state.script_for(&owned.id, true, 100, 8, false).await.is_err());
        assert!(state.rotate(&owned.id, true, 100, 8, false).await.is_err());
        assert!(state
            .script_for(&owned.id, true, 100, 7, false)
            .await
            .unwrap()
            .is_some());

        // Legacy unowned maps are admin-only and are not claimed by re-upload.
        let legacy = tiny_xml("L");
        let (unowned, _) = state
            .add_map(legacy.clone().into_bytes(), true, None, None, 0, 0, &Progress::default())
            .await
            .unwrap();
        assert!(!unowned.can_manage(0, 9, false));
        assert!(unowned.can_manage(0, 9, true));
        assert!(unowned.can_manage(100, 9, true));
        let err = state
            .add_map(legacy.into_bytes(), true, None, None, 0, 9, &Progress::default())
            .await
            .unwrap_err();
        assert!(err.contains("another user"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn maps_are_scoped_to_their_guild() {
        let dir = scratch_dir("guilds");
        let state = test_state_with(dir.clone(), 0, 0);
        state.load_all().await.unwrap();
        let xml = tiny_xml("G");
        let (a, _) = state
            .add_map(xml.clone().into_bytes(), true, None, None, 100, 7, &Progress::default())
            .await
            .unwrap();
        let (b, _) = state
            .add_map(xml.into_bytes(), true, None, None, 200, 7, &Progress::default())
            .await
            .unwrap();
        assert_ne!(a.id, b.id);
        assert_ne!(a.token, b.token);
        assert_eq!((a.guild_id, b.guild_id), (100, 200));
        assert!(a.can_manage(100, 7, false));
        assert!(!a.can_manage(200, 7, false));
        assert_eq!(state.all_meta_for(100, 7, false).await.len(), 1);
        assert_eq!(state.all_meta_for(200, 7, false).await.len(), 1);
        assert!(state.all_meta_for(100, 8, false).await.is_empty());
        assert!(state.storage_bytes_for(100, 7, false).await > 0);
        assert!(state.script_for(&a.id, true, 200, 7, false).await.is_err());
        assert!(state
            .script_for(&a.id, true, 100, 7, false)
            .await
            .unwrap()
            .is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn reconversion_is_allowed_when_the_caps_are_lower_than_the_map() {
        let dir = scratch_dir("caps-reconvert");
        let mut state = test_state_with(dir.clone(), 1, 1024 * 1024 * 1024);
        state.load_all().await.unwrap();
        let xml = tiny_xml("R");
        let (meta, _) = state
            .add_map(xml.clone().into_bytes(), true, None, None, 0, 0, &Progress::default())
            .await
            .unwrap();
        assert!(state.storage_bytes_for(0, 0, true).await > 0);

        // Lower both caps below the existing map, then force a re-conversion.
        // Replacing a map must not be blocked by a cap it already exceeds.
        state.config.storage_max_bytes = 1;
        state.maps.write().await.get_mut(&meta.id).unwrap().converter = "older".into();
        let (again, _) = state
            .add_map(xml.into_bytes(), true, None, None, 0, 0, &Progress::default())
            .await
            .unwrap();
        assert_eq!(again.id, meta.id);
        assert!(state.storage_bytes_for(0, 0, true).await > 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `MAP=<file.rbxl> cargo test -p bot --release real_map -- --ignored --nocapture`
    /// runs a real map through the upload pipeline (no API key) and serves it.
    #[tokio::test]
    #[ignore]
    async fn real_map() {
        let path = std::env::var("MAP").expect("set MAP to a map file");
        let dir = scratch_dir("real");
        let state = test_state(dir.clone());
        state.load_all().await.unwrap();
        let started = std::time::Instant::now();
        let (meta, script) = state.add_map(std::fs::read(&path).unwrap(), true, None, None, 0, 0, &Progress::default()).await.unwrap();
        println!("upload: {:?}, {} parts, script {} KB, notes {:?}, warnings {:?}", started.elapsed(), meta.total, script.len() / 1024, meta.issue_counts, meta.warnings);
        let started = std::time::Instant::now();
        let lean = walk(&state, &meta, true).await;
        let pages = meta.total.div_ceil(PAGE);
        println!("serving lean: {:?} for {pages} pages", started.elapsed());
        let started = std::time::Instant::now();
        let full = walk(&state, &meta, false).await;
        println!("serving full (older scripts): {:?}", started.elapsed());
        assert_eq!((lean.len(), full.len()), (meta.total, meta.total));
        let bytes: u64 = std::fs::read_dir(dir.join("maps").join(&meta.id).join("pages"))
            .unwrap()
            .map(|e| e.unwrap().metadata().unwrap().len())
            .sum();
        println!("pages on disk: {:.1} MB, {:.0} KB per page", bytes as f64 / 1048576.0, bytes as f64 / pages as f64 / 1024.0);
        // KEEP=1 leaves the stored map (e.g. to run the addon against it).
        if std::env::var("KEEP").is_ok() {
            println!("kept: {}", dir.join("maps").join(&meta.id).display());
        } else {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn pages_start_near_the_origin() {
        let row = |x: f64| {
            let mut row = vec![json!(null); 17];
            row[0] = json!(x);
            row[2] = json!([x, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1]);
            Value::Array(row)
        };
        let mut rows = vec![row(100.0), row(-5.0), row(20.0)];
        order_near_origin(&mut rows, [0.0, 0.0, 0.0]);
        let order: Vec<f64> = rows.iter().map(|r| r[0].as_f64().unwrap()).collect();
        assert_eq!(order, vec![-5.0, 20.0, 100.0]);
        // A row without a usable CFrame sorts last instead of breaking.
        let mut broken = vec![Value::Array(vec![json!("broken")]), row(3.0)];
        order_near_origin(&mut broken, [0.0; 3]);
        assert_eq!(broken[0][0], json!(3.0));

        // A big part covering the origin counts as near even if its centre is
        // far away; a rotated long box is measured along its real axes.
        let boxed = |name: f64, cf: [f64; 12], size: [f64; 3]| {
            let mut row = vec![json!(null); 17];
            row[0] = json!(name);
            row[2] = json!(cf);
            row[3] = json!(size);
            Value::Array(row)
        };
        let at = |x: f64| [x, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        let mut rows = vec![
            boxed(1.0, at(100.0), [2.0, 2.0, 2.0]),
            boxed(2.0, at(100.0), [200.0, 2.0, 2.0]),
            // Centre 10 studs away, but 20 long along its local z, turned to
            // lie along world x: reaches the origin.
            boxed(3.0, [10.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 1.0, 0.0, -1.0, 0.0, 0.0], [2.0, 2.0, 20.0]),
        ];
        order_near_origin(&mut rows, [0.0; 3]);
        let order: Vec<f64> = rows.iter().map(|r| r[0].as_f64().unwrap()).collect();
        assert_eq!(order, vec![2.0, 3.0, 1.0]);
    }

    #[tokio::test]
    async fn a_map_serves_only_its_configured_slots() {
        let dir = scratch_dir("slots");
        let mut state = test_state(dir.clone());
        state.config.http_max_inflight = 2;
        let first = state.page_slot("map").await;
        let second = state.page_slot("map").await;
        assert!(first.is_some() && second.is_some());
        assert!(state.page_slot("map").await.is_none(), "third request must wait");
        // Another map has slots of its own.
        assert!(state.page_slot("other").await.is_some());
        drop(first);
        assert!(state.page_slot("map").await.is_some(), "a freed slot is reused");
        // 0 turns the cap off.
        state.config.http_max_inflight = 0;
        for _ in 0..100 {
            assert!(state.page_slot("map").await.is_some());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Build a multi-row signs.json with a streaming writer, so the test
    /// itself doesn't allocate the whole file before the code under test does.
    fn write_signs(path: &std::path::Path, rows: &[(usize, String)]) {
        use std::io::{BufWriter, Write};
        let mut f = BufWriter::new(std::fs::File::create(path).unwrap());
        write!(f, "[").unwrap();
        for (i, (n, row)) in rows.iter().enumerate() {
            if i > 0 {
                write!(f, ",").unwrap();
            }
            write!(f, "[{},{}]", n, row).unwrap();
        }
        write!(f, "]").unwrap();
        f.flush().unwrap();
    }

    #[tokio::test]
    async fn streamed_sign_table_matches_the_old_builder_byte_for_byte() {
        let dir = scratch_dir("signs-stream-exact");
        let state = test_state(dir.clone());
        let (meta, _) = state
            .add_map(tiny_xml("Board").into_bytes(), true, None, None, 0, 0, &Progress::default())
            .await
            .unwrap();
        let path = dir.join("maps").join(&meta.id).join("signs.json");
        let rows: Vec<(usize, String)> = [1, 4, 9]
            .iter()
            .map(|n| (*n, serde_json::to_string(&sign_row(&format!("SIGN-TEXT-{n}"))).unwrap()))
            .collect();
        write_signs(&path, &rows);

        // What the old build_script produced: filter, signs_lua, then wrap
        // with the map id. The streamed table must be spelled identically.
        let data = std::fs::read(&path).unwrap();
        let parsed: Vec<(usize, Value)> = serde_json::from_slice(&data).unwrap();
        let usable: Vec<_> = parsed.into_iter().filter(|(_, row)| usable_sign_row(row)).collect();
        let expected = format!(
            "{{__mapid={},{}",
            lua_obfuscate::lua_quote(&meta.id),
            &crate::sign_text::signs_lua(&usable)[1..]
        );
        let script = state.build_script(&meta, true).await.unwrap();
        // Row-boundary line wrapping is whitespace in Lua, so compare the
        // token sequence with newlines removed.
        assert!(
            script.replace('\n', "").contains(&expected),
            "streamed table differed: {script}"
        );
        assert!(!script.contains("@@SIGNS@@"));
        assert!(script.contains(&format!("__mapid={}", lua_obfuscate::lua_quote(&meta.id))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_large_signs_file_is_baked_in_full_without_a_size_cap() {
        let dir = scratch_dir("signs-stream-large");
        let state = test_state(dir.clone());
        let (meta, _) = state
            .add_map(tiny_xml("Board").into_bytes(), true, None, None, 0, 0, &Progress::default())
            .await
            .unwrap();
        let path = dir.join("maps").join(&meta.id).join("signs.json");
        let bulk = serde_json::to_string(&sign_row(&"X".repeat(40_000))).unwrap();
        const LAST: &str = "LAST-SIGN-MARKER-5e8f21";
        let mut rows: Vec<(usize, String)> = (1..=200).map(|n| (n, bulk.clone())).collect();
        rows.push((201, serde_json::to_string(&sign_row(LAST)).unwrap()));
        write_signs(&path, &rows);
        assert!(std::fs::metadata(&path).unwrap().len() > 8_000_000);

        let script = state.build_script(&meta, true).await.unwrap();
        assert!(script.contains(LAST), "the last row was dropped");
        assert!(script.len() > 8_000_000, "sign text was truncated");

        // The legacy route streams the same file into its reply without a cap.
        let reply = state.signs_reply(&meta).await.unwrap();
        assert!(reply.windows(LAST.len()).any(|w| w == LAST.as_bytes()));
        assert!(reply.len() > 8_000_000, "sign reply was truncated");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn page_groups_include_ancestors_once() {
        // 1 Map > 2 House > 3 Stuff; 4 Tree (top level).
        let groups = vec![
            json!(["Map", "Folder", 0]),
            json!(["House", "Model", 1]),
            json!(["Stuff", "Folder", 2]),
            json!(["Tree", "Model", 0]),
        ];
        let row = |group: u64| {
            let mut r = vec![json!(null); 15];
            r.push(json!(group));
            Value::Array(r)
        };
        let page = [row(3), row(3), row(0), row(2)];
        assert_eq!(
            page_groups(&groups, &page),
            vec![
                json!([1, "Map", "Folder", 0]),
                json!([2, "House", "Model", 1]),
                json!([3, "Stuff", "Folder", 2]),
            ]
        );
        // Old maps: rows without a group field, no groups.json.
        let old = [Value::Array(vec![json!(null); 14])];
        assert!(page_groups(&[], &old).is_empty());
    }

    fn page_test_meta(id: &str, total: usize) -> MapMeta {
        MapMeta {
            id: id.into(),
            name: "Map".into(),
            origin: [0.0; 3],
            total,
            token: "test-token".into(),
            guild_id: 0,
            owner_id: 0,
            source_parts: total,
            exported_parts: total,
            skipped_parts: 0,
            unique_mesh_ids: 0,
            lights: 0,
            groups: 0,
            surface_guis: 0,
            signs: 0,
            issue_counts: Default::default(),
            warnings: Vec::new(),
            created_at: 0,
            version: 0,
            converter: String::new(),
            node_sub: None,
        }
    }

    /// Build a map with several pages, groups spanning page boundaries and a
    /// short final page. All files are in a fresh temp directory.
    fn raw_page_fixture(name: &str) -> (AppState, MapMeta, Vec<Value>, Vec<Value>, PathBuf) {
        let dir = scratch_dir(name);
        let state = test_state(dir.clone());
        let id = "rawpage000001".to_string();
        let total = PAGE * 4 + 17;
        let groups = vec![
            json!(["Map", "Folder", 0]),
            json!(["House", "Model", 1]),
            json!(["Stuff", "Folder", 2]),
            json!(["Tree", "Model", 0]),
        ];
        let items: Vec<Value> = (0..total)
            .map(|i| row(all_smooth(), json!([]), (i % 4 + 1) as u64, json!([])))
            .collect();
        let map_dir = dir.join("maps").join(&id);
        let pages = map_dir.join("pages");
        private_dir_all(&pages).unwrap();
        write_pages(&pages, &id, &items, &groups).unwrap();
        private_write(
            map_dir.join("groups.json").as_path(),
            &serde_json::to_vec(&groups).unwrap(),
        )
        .unwrap();
        let meta = page_test_meta(&id, total);
        let mut lean: Vec<Value> = items.clone();
        lean.iter_mut().for_each(lean_row);
        (state, meta, lean, groups, dir)
    }

    /// The RawValue path must be byte-identical to the old Value path for
    /// aligned starts, mid-page resumes and the short final page, with the
    /// same group subset in every reply.
    #[tokio::test]
    async fn raw_multi_page_matches_value_path() {
        let (state, meta, lean, groups, dir) = raw_page_fixture("raw-page-parity");
        for (start, limit) in [
            (0, MAX_BATCH),
            (250, MAX_BATCH),
            (PAGE - 1, PAGE + 1),
            (PAGE * 4, MAX_BATCH),
        ] {
            let want = limit.min(meta.total - start);
            let expected = serde_json::to_vec(&batch_reply(
                &meta.id,
                start,
                meta.total,
                lean[start..start + want].to_vec(),
                &groups,
            ))
            .unwrap();
            let got = state.page(&meta, start, limit, true).await.unwrap();
            assert_eq!(got, expected, "start={start} limit={limit}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Legacy full rows never enter the RawValue path and stay byte-identical.
    #[tokio::test]
    async fn raw_multi_page_leaves_legacy_full_rows_unchanged() {
        let (state, meta, lean, groups, dir) = raw_page_fixture("raw-page-legacy");
        let (start, limit) = (250, MAX_BATCH);
        let want = limit.min(meta.total - start);
        let mut full_rows: Vec<Value> = lean[start..start + want].to_vec();
        full_rows.iter_mut().for_each(full_row);
        let expected = serde_json::to_vec(&batch_reply(&meta.id, start, meta.total, full_rows, &groups)).unwrap();
        let got = state.page(&meta, start, limit, false).await.unwrap();
        assert_eq!(got, expected);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A page whose envelope disagrees with the map is ignored by the RawValue
    /// fast path and served by the original Value path instead.
    #[tokio::test]
    async fn malformed_page_falls_back_to_the_value_path() {
        let (state, meta, lean, groups, dir) = raw_page_fixture("raw-page-malformed");
        let page_path = dir.join("maps").join(&meta.id).join("pages").join("1.json");
        for corrupt in ["done", "start", "id"] {
            let bytes = std::fs::read(&page_path).unwrap();
            let mut page: Value = serde_json::from_slice(&bytes).unwrap();
            match corrupt {
                "done" => page["done"] = json!(true),
                "start" => page["start"] = json!(9999),
                _ => page["id"] = json!("other-map"),
            }
            private_write(page_path.as_path(), &serde_json::to_vec(&page).unwrap()).unwrap();
            let (start, limit) = (250, MAX_BATCH);
            let want = limit.min(meta.total - start);
            let expected = serde_json::to_vec(&batch_reply(
                &meta.id,
                start,
                meta.total,
                lean[start..start + want].to_vec(),
                &groups,
            ))
            .unwrap();
            let got = state.page(&meta, start, limit, true).await.unwrap();
            assert_eq!(got, expected, "corrupt {corrupt}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Unparseable JSON falls back too; the original path reports the error.
    #[tokio::test]
    async fn malformed_page_json_still_errors_after_fallback() {
        let (state, meta, _lean, _groups, dir) = raw_page_fixture("raw-page-bad-json");
        let page_path = dir.join("maps").join(&meta.id).join("pages").join("1.json");
        private_write(page_path.as_path(), b"{").unwrap();
        assert!(state.page(&meta, 250, MAX_BATCH, true).await.is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The group-id reader must accept any row width: 17 fields when a
    /// SurfaceGui is kept, short rows when trailing defaults were trimmed,
    /// and still reject non-arrays so malformed pages fall back.
    #[test]
    fn raw_row_group_reads_group_across_row_widths() {
        fn group_of(v: &Value) -> Result<usize, serde_json::Error> {
            let s = v.to_string();
            raw_row_group(serde_json::from_str::<&RawValue>(&s).unwrap())
        }

        // 17 fields: the non-empty SurfaceGui at index 16 must be ignored,
        // not rejected with "trailing characters" as the old tuple did.
        let mut sign = row(all_smooth(), json!([]), 7, json!([["SurfaceGui"]]));
        assert_eq!(sign.as_array().unwrap().len(), 17);
        assert_eq!(group_of(&sign).unwrap(), 7);
        // 16 fields: the group id itself, as stored for non-default groups.
        sign.as_array_mut().unwrap().truncate(16);
        assert_eq!(group_of(&sign).unwrap(), 7);
        // 15 and 14 fields: a missing group id defaults to 0.
        sign.as_array_mut().unwrap().truncate(15);
        assert_eq!(group_of(&sign).unwrap(), 0);
        sign.as_array_mut().unwrap().truncate(14);
        assert_eq!(group_of(&sign).unwrap(), 0);
        // Floats are ignored exactly as `page_groups`/`as_u64` ignore them.
        let mut float_group = row(all_smooth(), json!([]), 0, json!([]));
        float_group[15] = json!(3.0);
        assert_eq!(group_of(&float_group).unwrap(), 0);
        // Non-arrays are still hard errors, preserving the malformed fallback.
        assert!(group_of(&json!({"not": "a row"})).is_err());
    }

    /// A stored map built from a caller-supplied row per index, sharing the
    /// page/group layout of `raw_page_fixture`.
    fn raw_page_fixture_with(
        name: &str,
        make: impl Fn(usize) -> Value,
    ) -> (AppState, MapMeta, Vec<Value>, Vec<Value>, PathBuf) {
        let dir = scratch_dir(name);
        let state = test_state(dir.clone());
        let id = "rawcustom00001".to_string();
        let total = PAGE * 4 + 17;
        let groups = vec![
            json!(["Map", "Folder", 0]),
            json!(["House", "Model", 1]),
            json!(["Stuff", "Folder", 2]),
            json!(["Tree", "Model", 0]),
        ];
        let items: Vec<Value> = (0..total).map(make).collect();
        let map_dir = dir.join("maps").join(&id);
        let pages = map_dir.join("pages");
        private_dir_all(&pages).unwrap();
        write_pages(&pages, &id, &items, &groups).unwrap();
        private_write(
            map_dir.join("groups.json").as_path(),
            &serde_json::to_vec(&groups).unwrap(),
        )
        .unwrap();
        let meta = page_test_meta(&id, total);
        let mut lean: Vec<Value> = items;
        lean.iter_mut().for_each(lean_row);
        (state, meta, lean, groups, dir)
    }

    /// Regression + parity for maps with signs. A non-empty SurfaceGui leaves
    /// 17 fields in a lean row; the old fixed-width `RowGroup` tuple rejected
    /// field 16 with "trailing characters", so every v=2 multi-page request
    /// silently fell back to the slow `Value` path. Sign rows are placed at
    /// an aligned, a mid-page, a page-edge and the final-page batch start.
    #[tokio::test]
    async fn raw_multi_page_matches_value_path_with_seventeen_field_rows() {
        let studs = json!(["Studs", "Smooth", "Smooth", "Smooth", "Smooth", "Smooth"]);
        let (state, meta, lean, groups, dir) = raw_page_fixture_with("raw-page-17-fields", |i| {
            if i % 7 == 0 || i == 250 || i == PAGE - 1 || i == PAGE * 4 {
                row(studs.clone(), json!([]), (i % 4 + 1) as u64, json!([["SurfaceGui"]]))
            } else {
                row(all_smooth(), json!([]), (i % 4 + 1) as u64, json!([]))
            }
        });

        let sign_rows: Vec<usize> = lean
            .iter()
            .enumerate()
            .filter_map(|(i, r)| (r.as_array().unwrap().len() == 17).then_some(i))
            .collect();
        for at in [0, 250, PAGE - 1, PAGE * 4] {
            assert!(sign_rows.contains(&at), "start {at} must be a 17-field sign row");
        }

        let pages = dir.join("maps").join(&meta.id).join("pages");
        let loaded_groups = state.groups(&meta.id).await.unwrap();
        let mut activations = 0usize;
        for (start, limit) in [
            (0, MAX_BATCH),
            (250, MAX_BATCH),
            (PAGE - 1, PAGE + 1),
            (PAGE * 4, MAX_BATCH),
        ] {
            let want = limit.min(meta.total - start);
            let expected = serde_json::to_vec(&batch_reply(
                &meta.id,
                start,
                meta.total,
                lean[start..start + want].to_vec(),
                &groups,
            ))
            .unwrap();
            // The exact call `page()` makes for a v=2 request spanning pages.
            let raw = raw_multi_page(&pages, &meta.id, start, want, meta.total, &loaded_groups).unwrap();
            assert!(raw.is_some(), "v=2 fast path fell back at start={start}");
            assert_eq!(raw.unwrap(), expected, "fast-path bytes at start={start}");
            assert_eq!(
                state.page(&meta, start, limit, true).await.unwrap(),
                expected,
                "public route at start={start}"
            );
            activations += 1;
        }
        assert_eq!(activations, 4);
        println!(
            "v=2 fast-path activations: {activations}/4 batch requests (17-field rows at {sign_rows:?}; \
             {} of {} rows are 17 fields)",
            sign_rows.len(),
            lean.len()
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Parity for short rows: 14 fields (all trailing defaults trimmed) and
    /// 15 fields (non-default surfaces and lights, but default group and
    /// SurfaceGuis). The visitor must default the missing group id to 0.
    #[tokio::test]
    async fn raw_multi_page_matches_value_path_with_short_rows() {
        let studs = json!(["Studs", "Smooth", "Smooth", "Smooth", "Smooth", "Smooth"]);
        let lights = json!([["PointLight"]]);
        let (state, meta, lean, groups, dir) = raw_page_fixture_with("raw-page-short-rows", |i| match i % 3 {
            0 => row(all_smooth(), json!([]), 0, json!([])),
            1 => row(studs.clone(), lights.clone(), 0, json!([])),
            _ => row(all_smooth(), json!([]), (i % 4 + 1) as u64, json!([])),
        });
        let count = |len| lean.iter().filter(|r| r.as_array().unwrap().len() == len).count();
        let (short14, short15) = (count(14), count(15));
        assert!(short14 > 0 && short15 > 0, "fixture needs both short-row widths");

        let pages = dir.join("maps").join(&meta.id).join("pages");
        let loaded_groups = state.groups(&meta.id).await.unwrap();
        for (start, limit) in [
            (0, MAX_BATCH),
            (250, MAX_BATCH),
            (PAGE - 1, PAGE + 1),
            (PAGE * 4, MAX_BATCH),
        ] {
            let want = limit.min(meta.total - start);
            let expected = serde_json::to_vec(&batch_reply(
                &meta.id,
                start,
                meta.total,
                lean[start..start + want].to_vec(),
                &groups,
            ))
            .unwrap();
            let raw = raw_multi_page(&pages, &meta.id, start, want, meta.total, &loaded_groups).unwrap();
            assert!(raw.is_some(), "short rows fell back at start={start}");
            assert_eq!(raw.unwrap(), expected, "start={start}");
            assert_eq!(state.page(&meta, start, limit, true).await.unwrap(), expected, "start={start}");
        }
        println!("short-row parity: {short14} fourteen-field and {short15} fifteen-field rows");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// `MAP=<file.rbxl> cargo test -p bot --release real_map_multi_page_perf -- --ignored --nocapture`
    /// Serves the map exactly as the default loader asks for it (v=2, 2,000 rows
    /// per request), including group extraction from every raw row.
    #[tokio::test]
    #[ignore]
    async fn real_map_multi_page_perf() {
        let path = std::env::var("MAP").expect("set MAP to a map file");
        let dir = scratch_dir("real-multi-page");
        let state = test_state(dir.clone());
        state.load_all().await.unwrap();
        let (meta, _) = state
            .add_map(std::fs::read(&path).unwrap(), true, None, None, 0, 0, &Progress::default())
            .await
            .unwrap();
        let started = Instant::now();
        let rows = walk_limit(&state, &meta, MAX_BATCH, true).await;
        println!(
            "serving v=2 {MAX_BATCH}-row batches: {:?} for {} requests (group extraction included)",
            started.elapsed(),
            meta.total.div_ceil(MAX_BATCH)
        );
        assert_eq!(rows.len(), meta.total);
        let _ = std::fs::remove_dir_all(dir);
    }
}
