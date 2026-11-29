//! Terrain as uploaded meshes (see `rbx_map::terrain`).
//!
//! SCP:RP addons can't edit terrain, and a script can't make a mesh, so the
//! terrain's surface is uploaded: each material's texture as an Image asset,
//! each surface piece as a glTF Model asset (Roblox turns it into a MeshPart;
//! the model is downloaded again for the mesh id it got). Both need
//! `ROBLOX_API_KEY` to have Assets write (and Legacy Asset, for the download);
//! assets are created for the configured user or automation group. Everything
//! is cached by content and creator in
//! `ASSET_CACHE_DIR/terrain_assets/<creator>/<sha256>.id` (by default
//! `DATA_DIR/terrain_assets`), so a map is uploaded once
//! per owner.
//!
//! The map then gets a part per piece, showing the mesh, and invisible
//! collider plates to stand on. If anything can't be uploaded, the terrain
//! comes as blocks instead.

use crate::config::Config;
use crate::pace::Pace;
use crate::progress::Progress;
use crate::union_assets::{request, request_error};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use rbx_map::terrain::{MeshPiece, Pieces, Terrain, Textures};
use reqwest::multipart::{Form, Part};
use reqwest::redirect::Policy;
use reqwest::{Client, StatusCode};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Open Cloud (see `Uploader::api`).
const API: &str = "https://apis.roblox.com";
const UPLOADS: &str = "/assets/v1/assets";
const OPERATIONS: &str = "/assets/v1/operations";
const INTROSPECT: &str = "/api-keys/v1/introspect";
const DELIVERY_PATH: &str = "/asset-delivery-api/v1/assetId";
/// Uploads in flight at once (sent, or being processed by Roblox, which is
/// most of an upload's time). What they may send is kept within Roblox's
/// rate limits by what it says (see `pace`), so this only bounds the work
/// waiting on Roblox at once. Double-sided mesh preparation has its own,
/// larger pool and keeps this many upload workers busy.
pub(crate) const UPLOAD_PARALLEL: usize = 16;
const ATTEMPTS: u32 = 5;
/// How long to wait before trying failed uploads again.
const RETRY_AFTER: Duration = Duration::from_secs(10);
/// How long to wait for Roblox to process one upload.
const PROCESSING: Duration = Duration::from_secs(300);
/// When to ask whether Roblox has processed an upload: first after this...
const FIRST_CHECK: Duration = Duration::from_secs(1);
/// ...then this often (it was every 2 s from the start).
const CHECK_EVERY: Duration = Duration::from_millis(1500);
/// Keep batch uploads comfortably below Open Cloud's 20 MB per-call limit.
pub(crate) const MODEL_BATCH_BYTES: usize = 16 * 1024 * 1024;
/// A conservative importer-work guard while real terrain batches are measured.
pub(crate) const MODEL_BATCH_TRIANGLES: usize = 100_000;
/// Most single-mesh glTFs sent in one Roblox Model create operation.
pub(crate) const MODEL_BATCH_ITEMS: usize = 20;
const MODEL_CACHE_VERSION: u64 = 1;
/// What was made of a map's terrain.
#[derive(Default, Debug)]
pub struct Report {
    /// Mesh parts (uploaded pieces).
    pub meshes: usize,
    /// Invisible collider plates.
    pub colliders: usize,
    /// Blocks, when the terrain couldn't be uploaded.
    pub blocks: usize,
    /// Assets uploaded for the first time (the rest were cached). Roblox
    /// won't show a new mesh in game until its moderation has passed, so the
    /// terrain can be missing for a while after an upload makes new ones.
    pub uploaded: usize,
    /// Of those, how many Roblox said were still being reviewed.
    pub reviewing: usize,
    /// Pieces that couldn't be uploaded, shown as blocks instead.
    pub failed_pieces: usize,
    /// Why the terrain (or some of it) came as blocks (not when there's no
    /// key).
    pub error: Option<String>,
}

/// A map's terrain, its meshes and colliders being worked out in the
/// background (with an API key) while the rest of the upload goes on.
pub struct Started {
    terrain: Arc<Terrain>,
    shapes: Option<tokio::task::JoinHandle<(Vec<MeshPiece>, Vec<Value>)>>,
}

/// Start working out `terrain`'s meshes (cut into pieces by `layout`) and
/// colliders, on other threads: it's seconds of work (ACF: ~16 s), and the
/// steps before terrain spend theirs waiting on Roblox. Only the work moves;
/// what's made and uploaded, and when, is as before (see [`build`]).
pub fn start(config: &Config, terrain: Terrain, layout: Pieces) -> Started {
    let terrain = Arc::new(terrain);
    let shapes = config.roblox_api_key.as_ref().map(|_| {
        let (shapes, detail, looks) = (
            terrain.clone(),
            config.terrain_colliders,
            config.terrain_textures,
        );
        tokio::task::spawn_blocking(move || shapes.shapes(layout, detail, looks))
    });
    Started { terrain, shapes }
}

/// The terrain's parts: meshes and colliders if they could be uploaded (with
/// blocks where a piece couldn't), else blocks.
pub async fn build(config: &Config, started: Started, progress: &Progress) -> (Vec<Value>, Report) {
    let Started { terrain, shapes } = started;
    let mut report = Report::default();
    if let (Some(key), Some(shapes)) = (config.roblox_api_key.clone(), shapes) {
        match meshes(config, &key, terrain.clone(), shapes, progress).await {
            Ok(done) => {
                report.meshes = done.rows.len();
                report.colliders = done.colliders.len();
                report.uploaded = done.uploader.uploaded.load(Ordering::Relaxed);
                report.reviewing = done.uploader.reviewing.load(Ordering::Relaxed);
                report.failed_pieces = done.failed;
                report.error = done.error;
                let tiles = done.failed_tiles;
                let blocks = if tiles.is_empty() {
                    Vec::new()
                } else {
                    let terrain = terrain.clone();
                    tokio::task::spawn_blocking(move || terrain.blocks_in(&tiles))
                        .await
                        .unwrap_or_default()
                };
                report.blocks = blocks.len();
                return (
                    done.rows
                        .into_iter()
                        .chain(done.colliders)
                        .chain(blocks)
                        .collect(),
                    report,
                );
            }
            Err(e) => report.error = Some(e),
        }
    }
    progress.stage("Making the terrain from blocks");
    let blocks = tokio::task::spawn_blocking(move || terrain.blocks(false))
        .await
        .unwrap_or_default();
    report.blocks = blocks.len();
    (blocks, report)
}

/// What [`meshes`] made.
struct Meshes {
    rows: Vec<Value>,
    colliders: Vec<Value>,
    uploader: Arc<Uploader>,
    /// Pieces that couldn't be uploaded, the tiles they cover (blocks go
    /// there instead), and the first error.
    failed: usize,
    failed_tiles: Vec<[i64; 3]>,
    error: Option<String>,
}

/// Mesh parts and colliders (`shapes`, being worked out), uploading what
/// isn't cached yet. A piece refused before any create POST is tried again
/// once the rest are done; a create that was dispatched is never sent again,
/// so its piece is left out (see [`Meshes`]), unless they all fail, which is
/// an error (as is not getting in with the key).
async fn meshes(
    config: &Config,
    key: &str,
    terrain: Arc<Terrain>,
    shapes: tokio::task::JoinHandle<(Vec<MeshPiece>, Vec<Value>)>,
    progress: &Progress,
) -> Result<Meshes, String> {
    progress.stage("Working out the terrain");
    let (pieces, colliders) = shapes.await.map_err(|e| e.to_string())?;
    let uploader = Arc::new(Uploader::connect(config, key).await?);
    upload(
        uploader,
        &terrain,
        pieces,
        colliders,
        config.terrain_textures,
        progress,
    )
    .await
}

/// Whether a create POST was dispatched. Roblox documents no idempotency
/// guarantee for asset creation, so *any* dispatched request — including a
/// 429, 4xx, 5xx, 3xx, malformed 200 or network error — may have created an
/// asset. Only a failure caught before a POST can be safely tried again in
/// another shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CreateFailure {
    /// Caught locally before any POST (invalid or oversize input).
    Preflight,
    /// A create POST was sent; its outcome, even a refusal, is not proof that
    /// no asset exists. Poll a known id only; never send another create.
    Dispatched,
}

#[derive(Clone, Debug)]
pub(crate) struct CreateError {
    pub(crate) kind: CreateFailure,
    pub(crate) message: String,
}

impl CreateError {
    fn new(kind: CreateFailure, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    /// Whether another shape may be attempted without risking a duplicate.
    pub(crate) fn may_repost(&self) -> bool {
        matches!(self.kind, CreateFailure::Preflight)
    }
}

impl std::fmt::Display for CreateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// A piece's mesh (and painted texture, if it has one), or its first error.
type PieceDone = (
    usize,
    MeshPiece,
    Result<(String, Option<String>), CreateError>,
);

/// What one upload task produced. Only a batch refused *before* a POST (bad
/// local input) sends its pieces back for singleton uploads; anything a POST
/// touched is a failure with a known create category and no retry.
enum WorkDone {
    Pieces(Vec<PieceDone>),
    Retry(Vec<(usize, MeshPiece)>),
}

/// Upload pieces without painted textures as one Model. Each piece's original
/// index is its mesh label in the merged glTF, so every id maps back to it.
async fn upload_batch(uploader: Arc<Uploader>, batch: Vec<(usize, MeshPiece)>) -> WorkDone {
    let inputs: Vec<(String, Vec<u8>)> = batch
        .iter()
        .map(|(n, piece)| (n.to_string(), piece.gltf.clone()))
        .collect();
    match uploader.model_meshes_typed(inputs).await {
        Ok(mapped)
            if mapped.len() == batch.len()
                && mapped
                    .iter()
                    .zip(&batch)
                    .all(|((label, _), (n, _))| label == &n.to_string()) =>
        {
            let mut done = Vec::with_capacity(batch.len());
            for ((n, piece), (_, id)) in batch.into_iter().zip(mapped) {
                // A batched mesh is the same asset a singleton upload would
                // have made: keep the old per-piece cache useful as well.
                uploader.remember_mesh(&piece.gltf, &id).await;
                done.push((n, piece, Ok((id, None))));
            }
            WorkDone::Pieces(done)
        }
        Ok(_) => {
            // The Model was created and remembered: its mesh mapping failed,
            // so only another read of that known id could help. No re-POST.
            let error = CreateError::new(
                CreateFailure::Dispatched,
                "batch mesh ids did not match their pieces",
            );
            WorkDone::Pieces(
                batch
                    .into_iter()
                    .map(|(n, piece)| (n, piece, Err(error.clone())))
                    .collect(),
            )
        }
        Err(e) if e.may_repost() => WorkDone::Retry(batch),
        Err(e) => WorkDone::Pieces(
            batch
                .into_iter()
                .map(|(n, piece)| (n, piece, Err(e.clone())))
                .collect(),
        ),
    }
}

/// [`meshes`]' uploads, with `uploader`. With [`Textures::Roblox`] there are
/// no textures to upload, only meshes (see [`row`]). Pieces without a painted
/// texture go up together in small Models (one Roblox operation for up to 20
/// pieces); the first upload of each is followed by the old singleton path if
/// a batch is refused. Tiling and painted textures stay individual images.
async fn upload(
    uploader: Arc<Uploader>,
    terrain: &Terrain,
    pieces: Vec<MeshPiece>,
    colliders: Vec<Value>,
    looks: Textures,
    progress: &Progress,
) -> Result<Meshes, String> {
    let total = pieces.len();

    // Everything at once, as far as `Uploader` lets it go: the tiling
    // textures (one per material used by pieces without their own), and each
    // painted piece's mesh and texture beside it. Unpainted pieces are grouped
    // into batches, unless the old cache already knows their mesh. A piece's
    // row needs its tiling texture, looked up once all are done. What fails
    // is tried again once the rest are done.
    let materials: BTreeSet<u8> = match looks {
        Textures::Roblox => BTreeSet::new(),
        Textures::Painted => pieces
            .iter()
            .filter(|p| p.texture.is_none())
            .map(|p| p.material)
            .collect(),
    };
    let mut textures: std::collections::HashMap<u8, Result<String, CreateError>> =
        std::collections::HashMap::new();
    let mut waiting: Vec<(usize, MeshPiece)> = pieces.into_iter().enumerate().collect();
    let mut error: Option<String> = None;
    let mut rows: Vec<(usize, Value)> = Vec::new();
    // Home tiles of pieces that made it: a failed piece's blocks must not
    // cover ground these pieces still draw (see `fallback_tiles`).
    let mut ok_home: HashSet<[i64; 3]> = HashSet::new();
    for round in 0..2 {
        let redo: Vec<u8> = materials
            .iter()
            .copied()
            .filter(|m| match textures.get(m) {
                None => true,
                Some(Ok(_)) => false,
                Some(Err(e)) => e.may_repost(),
            })
            .collect();
        if round == 1 {
            if redo.is_empty() && waiting.is_empty() {
                break;
            }
            tokio::time::sleep(RETRY_AFTER).await;
        }
        let label = if round == 0 {
            "Uploading terrain"
        } else {
            "Trying failed terrain uploads again"
        };
        let counter = progress.counter(label, redo.len() + waiting.len());
        let mut tiling = tokio::task::JoinSet::new();
        for material in redo {
            let (uploader, png) = (uploader.clone(), terrain.texture(material));
            tiling.spawn(async move { (material, uploader.texture(&png).await) });
        }
        let mut meshes: tokio::task::JoinSet<WorkDone> = tokio::task::JoinSet::new();
        let mut made: Vec<PieceDone> = Vec::new();
        let mut batch: Vec<(usize, MeshPiece)> = Vec::new();
        let mut batch_bytes = 0usize;
        let mut batch_triangles = 0usize;
        for (n, piece) in std::mem::take(&mut waiting) {
            // Only the first round batches; a retry goes back to the simple
            // per-piece upload, which is what failed bits get below as well.
            if round == 0 && piece.texture.is_none() {
                if let Some(id) = uploader.remembered_mesh(&piece.gltf).await {
                    counter.tick();
                    made.push((n, piece, Ok((id, None))));
                    continue;
                }
                if piece.gltf.len() <= MODEL_BATCH_BYTES
                    && piece.triangles <= MODEL_BATCH_TRIANGLES
                {
                    if !batch.is_empty()
                        && (batch.len() >= MODEL_BATCH_ITEMS
                            || batch_bytes.saturating_add(piece.gltf.len()) > MODEL_BATCH_BYTES
                            || batch_triangles.saturating_add(piece.triangles)
                                > MODEL_BATCH_TRIANGLES)
                    {
                        let (uploader, batch) = (uploader.clone(), std::mem::take(&mut batch));
                        meshes.spawn(async move { upload_batch(uploader, batch).await });
                        batch_bytes = 0;
                        batch_triangles = 0;
                    }
                    batch_bytes = batch_bytes.saturating_add(piece.gltf.len());
                    batch_triangles = batch_triangles.saturating_add(piece.triangles);
                    batch.push((n, piece));
                    continue;
                }
            }
            let uploader = uploader.clone();
            meshes.spawn(async move {
                let (mesh, painted) = match &piece.texture {
                    Some(png) => {
                        let (mesh, painted) =
                            tokio::join!(uploader.mesh(&piece), uploader.texture(png));
                        (mesh, painted.map(Some))
                    }
                    None => (uploader.mesh(&piece).await, Ok(None)),
                };
                let done = mesh.and_then(|mesh| painted.map(|painted| (mesh, painted)));
                WorkDone::Pieces(vec![(n, piece, done)])
            });
        }
        if !batch.is_empty() {
            let (uploader, batch) = (uploader.clone(), batch);
            meshes.spawn(async move { upload_batch(uploader, batch).await });
        }
        while let Some(done) = tiling.join_next().await {
            counter.tick();
            let (material, id) = done.map_err(|e| e.to_string())?;
            textures.insert(material, id);
        }
        while let Some(done) = meshes.join_next().await {
            match done.map_err(|e| e.to_string())? {
                WorkDone::Pieces(results) => {
                    for (n, piece, done) in results {
                        counter.tick();
                        made.push((n, piece, done));
                    }
                }
                WorkDone::Retry(items) => {
                    for (n, piece) in items {
                        let uploader = uploader.clone();
                        meshes.spawn(async move {
                            let done = uploader.mesh(&piece).await.map(|id| (id, None));
                            WorkDone::Pieces(vec![(n, piece, done)])
                        });
                    }
                }
            }
        }
        // Rows for pieces with their mesh and texture; the rest wait.
        let mut still = Vec::new();
        for (n, piece, done) in made.drain(..) {
            if let (Ok((mesh, None)), Textures::Roblox) = (&done, looks) {
                ok_home.extend(piece.home_tiles.iter().copied());
                rows.push((n, row(terrain, &piece, mesh)));
                continue;
            }
            let texture = match &done {
                Ok((_, Some(painted))) => Ok(painted.clone()),
                Ok((_, None)) => textures.get(&piece.material).cloned().unwrap_or_else(|| {
                    Err(CreateError::new(CreateFailure::Dispatched, "no texture"))
                }),
                Err(e) => Err(e.clone()),
            };
            match (done, texture) {
                (Ok((mesh, _)), Ok(texture)) => {
                    ok_home.extend(piece.home_tiles.iter().copied());
                    rows.push((n, piece.row(&mesh, &texture, terrain.group)))
                }
                (Err(e), _) | (_, Err(e)) => {
                    error.get_or_insert(e.to_string());
                    // A dispatched create may have made an asset: no second
                    // POST, so this piece stays a block. Only a preflight
                    // failure can be tried again in another shape.
                    if e.may_repost() {
                        still.push((n, piece));
                    }
                }
            }
        }
        waiting = still;
    }
    if rows.is_empty() && total > 0 {
        return Err(error.unwrap_or_else(|| "no terrain piece uploaded".into()));
    }
    rows.sort_by_key(|(n, _)| *n);
    Ok(Meshes {
        rows: rows.into_iter().map(|(_, row)| row).collect(),
        colliders,
        uploader,
        failed: waiting.len(),
        failed_tiles: fallback_tiles(&waiting, &ok_home),
        error,
    })
}

/// Tiles to turn into blocks for the pieces that failed to upload. Each
/// piece's `tiles` include tiles its triangles only *reach* into, and those
/// tiles are usually another piece's home: turning them into whole-tile
/// blocks would cover that piece's uploaded mesh. Keep such a tile only when
/// a failed piece owns it too. Tiles owned solely by pieces that uploaded are
/// left to their meshes, so a failed triangle reaching only into such a tile
/// leaves a gap there — whole-tile blocks cannot fill it without an overlay.
/// This does not resolve the shared-tile case: a tile owned by both a failed
/// and a successful piece still gets blocks, which cover the latter's part.
fn fallback_tiles(failed: &[(usize, MeshPiece)], ok_home: &HashSet<[i64; 3]>) -> Vec<[i64; 3]> {
    let failed_home: HashSet<[i64; 3]> = failed
        .iter()
        .flat_map(|(_, p)| p.home_tiles.iter().copied())
        .collect();
    let ok_only: HashSet<[i64; 3]> = ok_home.difference(&failed_home).copied().collect();
    let mut out: Vec<[i64; 3]> = failed
        .iter()
        .flat_map(|(_, p)| p.tiles.iter().copied())
        .filter(|t| !ok_only.contains(t))
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// A piece's row with Roblox's own texture of its material, tinted the
/// map's colour of it; water, which has none, in the map's water colour.
fn row(terrain: &Terrain, piece: &MeshPiece, mesh: &str) -> Value {
    match terrain.roblox_texture(piece.material) {
        Some((texture, tint)) => {
            piece.row_tinted(mesh, Some(&texture), tint, [1.0; 3], terrain.group)
        }
        None => piece.row_tinted(
            mesh,
            None,
            [1.0; 3],
            terrain.color(piece.material),
            terrain.group,
        ),
    }
}

/// Who public Roblox asset pages show as the owner. A configured group avoids
/// exposing the API key owner's user identity; Roblox always shows one creator.
#[derive(Clone, Debug)]
enum Creator {
    User(String),
    Group(u64),
}

impl Creator {
    fn creation_context(&self) -> Value {
        match self {
            Self::User(id) => json!({ "creator": { "userId": id } }),
            Self::Group(id) => json!({ "creator": { "groupId": id.to_string() } }),
        }
    }

    /// Asset ids are private to their creator. Never reuse an account's cache
    /// under a different owner, or switching to an automation group would keep
    /// serving assets that still publicly belong to the old account.
    fn cache_namespace(&self) -> String {
        match self {
            Self::User(id) => format!("user-{id}"),
            Self::Group(id) => format!("group-{id}"),
        }
    }
}

/// Only a non-empty numeric asset id is a usable cache entry.
async fn read_cached_id(path: &Path) -> Option<String> {
    let id = tokio::fs::read_to_string(path).await.ok()?;
    let id = id.trim();
    (!id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit())).then(|| id.to_string())
}

/// Uploads assets for the configured Roblox creator, remembering what it made
/// (also used for double-sided meshes, see `double_sided`).
pub(crate) struct Uploader {
    /// Signed asset URLs, followed through the CDN's redirects. These carry
    /// no key (the capability is in the URL itself).
    client: Client,
    /// Credentialed Open Cloud calls: redirects are disabled so a 3xx cannot
    /// replay `x-api-key` (or the key in `owner`'s body) to another host.
    api_client: Client,
    key: String,
    /// Where Open Cloud is (`API`; a stand-in in tests).
    api: String,
    cache: PathBuf,
    /// User or group id the assets are created for.
    creator: Creator,
    /// Assets created so far, and how many of them Roblox was still
    /// reviewing when it had processed them.
    uploaded: AtomicUsize,
    reviewing: AtomicUsize,
    /// Uploads in flight (see [`UPLOAD_PARALLEL`]).
    slots: tokio::sync::Semaphore,
    /// Each kind of request kept within Roblox's rate limits: uploads,
    /// asking about them, downloads.
    creates: Pace,
    checks: Pace,
    downloads: Pace,
}

impl Uploader {
    /// An uploader for `key`, caching ids in `DATA_DIR/terrain_assets`.
    pub(crate) async fn connect(config: &Config, key: &str) -> Result<Uploader, String> {
        Self::connect_to(config, key, API).await
    }

    /// [`Uploader::connect`], with Open Cloud at `api`.
    pub(crate) async fn connect_to(
        config: &Config,
        key: &str,
        api: &str,
    ) -> Result<Uploader, String> {
        let client = Client::builder()
            .timeout(Duration::from_secs(120))
            .redirect(Policy::none())
            .dns_resolver(Arc::new(crate::commands::upload_url::PublicOnly))
            .build()
            .map_err(|e| e.to_string())?;
        // Tests run the asset server on loopback, which the public-only
        // resolver would refuse; only a test build gets the plain client.
        let client = if cfg!(test) {
            Client::builder()
                .timeout(Duration::from_secs(120))
                .redirect(Policy::none())
                .build()
                .map_err(|e| e.to_string())?
        } else {
            client
        };
        let api_client = Client::builder()
            .timeout(Duration::from_secs(120))
            .redirect(Policy::none())
            .build()
            .map_err(|e| e.to_string())?;
        let mut uploader = Uploader {
            client,
            api_client,
            key: key.to_string(),
            api: api.trim_end_matches('/').to_string(),
            cache: PathBuf::new(),
            creator: Creator::User(String::new()),
            uploaded: AtomicUsize::new(0),
            reviewing: AtomicUsize::new(0),
            slots: tokio::sync::Semaphore::new(UPLOAD_PARALLEL),
            creates: Pace::default(),
            checks: Pace::default(),
            downloads: Pace::default(),
        };
        uploader.creator = match config.roblox_creator_group_id {
            Some(group_id) => Creator::Group(group_id),
            None => Creator::User(uploader.owner().await?),
        };
        uploader.cache = config
            .asset_cache_dir
            .join("terrain_assets")
            .join(uploader.creator.cache_namespace());
        let _ = tokio::fs::create_dir_all(&uploader.cache).await;
        Ok(uploader)
    }

    /// A GET to Open Cloud (`path` on `api`), paced by `pace`, retrying rate
    /// limits and server errors as `union_assets::request` does.
    async fn get(&self, path: &str, pace: &Pace, id: &str) -> Result<Vec<u8>, String> {
        let mut delay = Duration::from_secs(1);
        for attempt in 1..=ATTEMPTS {
            let turn = pace.turn().await;
            let response = match self
                .api_client
                .get(format!("{}{path}", self.api))
                .header("x-api-key", &self.key)
                .send()
                .await
            {
                Ok(response) => response,
                Err(_) if attempt == 1 => {
                    drop(turn);
                    tokio::time::sleep(delay).await;
                    delay *= 2;
                    continue;
                }
                Err(e) => return Err(request_error(id, &e)),
            };
            turn.saw(&response);
            let status = response.status();
            if (status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error())
                && attempt < ATTEMPTS
            {
                // A 429 holds back every request of the kind (see `pace`).
                if status.is_server_error() {
                    tokio::time::sleep(delay).await;
                }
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
            return response
                .bytes()
                .await
                .map(|b| b.to_vec())
                .map_err(|e| request_error(id, &e));
        }
        Err(format!("asset {id}: gave up after retries"))
    }

    /// The bytes of asset `id` (via Open Cloud's Asset Delivery API).
    pub(crate) async fn download(&self, id: &str) -> Result<Vec<u8>, String> {
        let body = self
            .get(&format!("{DELIVERY_PATH}/{id}"), &self.downloads, id)
            .await?;
        let location = serde_json::from_slice::<Value>(&body)
            .ok()
            .and_then(|v| v["location"].as_str().map(str::to_string))
            .ok_or_else(|| format!("asset {id}: no download location"))?;
        let location = crate::union_assets::validate_asset_location(&location)
            .map_err(|why| format!("asset {id}: {why}"))?;
        request(self.client.get(location), id).await
    }

    /// The mesh id of a glTF uploaded as a model (cached by content).
    pub(crate) async fn model_mesh(&self, gltf: &[u8]) -> Result<String, String> {
        self.model_mesh_typed(gltf).await.map_err(|e| e.message)
    }

    pub(crate) async fn model_mesh_typed(&self, gltf: &[u8]) -> Result<String, CreateError> {
        self.cached(gltf, || async {
            let model = self
                .upload("Model", gltf, "mesh.gltf", "model/gltf+json")
                .await?;
            self.mesh_id(&model).await
        })
        .await
    }

    /// Upload several of the exact single-mesh glTFs made by
    /// `rbx_map::mesh::double_sided_gltf` as one Model, returning each label's
    /// mesh id in input order. All merging and bounds checking happens before
    /// any asset request. The resulting Model id is remembered before its
    /// download so a failed mapping can be retried without another upload.
    #[cfg(test)]
    pub(crate) async fn model_meshes(
        &self,
        inputs: Vec<(String, Vec<u8>)>,
    ) -> Result<Vec<(String, String)>, String> {
        self.model_meshes_typed(inputs).await.map_err(|e| e.message)
    }

    /// The same, with the create category kept for the batch fallback.
    pub(crate) async fn model_meshes_typed(
        &self,
        inputs: Vec<(String, Vec<u8>)>,
    ) -> Result<Vec<(String, String)>, CreateError> {
        // Local validation happens before any POST: only this failure may be
        // tried again in another shape (e.g. one singleton per piece).
        let gltf = merge_model_gltfs(&inputs)
            .map_err(|e| CreateError::new(CreateFailure::Preflight, e))?;
        let labels: Vec<String> = inputs.iter().map(|(label, _)| label.clone()).collect();
        let hash = Sha256::digest(&gltf)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        let mesh_key = format!("{hash}.meshes");
        if let Some(ids) = self.remembered_model_meshes(&mesh_key, &labels).await {
            return Ok(labels.into_iter().zip(ids).collect());
        }

        let model_key = format!("{hash}.model");
        let model = match self.remembered_id(&model_key).await {
            Some(id) => id,
            None => {
                let id = self
                    .upload("Model", &gltf, "model.gltf", "model/gltf+json")
                    .await?;
                self.remember_id(&model_key, &id).await;
                id
            }
        };
        let doc = self.model_document(&model).await?;
        let mapped = map_model_mesh_ids(&doc, &labels).map_err(|e| {
            CreateError::new(CreateFailure::Dispatched, format!("model {model}: {e}"))
        })?;
        let cache = json!({
            "version": MODEL_CACHE_VERSION,
            "meshes": mapped.iter().map(|(label, id)| (label, id)).collect::<BTreeMap<_, _>>(),
        });
        let path = self.cache.join(format!("{mesh_key}.json"));
        // Another conversion may have installed the same content-keyed map
        // while we were uploading. Re-read it before deciding to write: a
        // validated entry is kept, never replaced blindly.
        if self.remembered_model_meshes(&mesh_key, &labels).await.is_none() {
            let _ = crate::storage::write_cache_if_absent(&path, cache.to_string().as_bytes()).await;
        }
        Ok(mapped)
    }

    /// The user the API key belongs to.
    async fn owner(&self) -> Result<String, String> {
        let introspect = self
            .api_client
            .post(format!("{}{INTROSPECT}", self.api))
            .header("content-type", "application/json")
            .body(json!({ "apiKey": self.key }).to_string());
        let body = request(introspect, "key").await?;
        let info: Value = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
        match &info["authorizedUserId"] {
            Value::Number(n) => n.as_u64().filter(|id| *id > 0).map(|id| id.to_string()),
            Value::String(s) => s
                .parse::<u64>()
                .ok()
                .filter(|id| *id > 0)
                .map(|id| id.to_string()),
            _ => None,
        }
        .ok_or_else(|| "can't tell whose API key ROBLOX_API_KEY is".into())
    }

    /// The image id for a material's texture.
    async fn texture(&self, png: &[u8]) -> Result<String, CreateError> {
        self.image_typed(png).await
    }

    /// Upload a PNG (once) and return its image id.
    pub(crate) async fn image(&self, png: &[u8]) -> Result<String, String> {
        self.image_typed(png).await.map_err(|e| e.message)
    }

    pub(crate) async fn image_typed(&self, png: &[u8]) -> Result<String, CreateError> {
        self.cached(png, || {
            self.upload("Image", png, "texture.png", "image/png")
        })
        .await
    }

    /// The mesh id for a piece: upload it as a model, then read the MeshPart's
    /// legacy MeshId or newer MeshContent from the model Roblox made of it.
    async fn mesh(&self, piece: &MeshPiece) -> Result<String, CreateError> {
        self.cached(&piece.gltf, || async {
            let model = self
                .upload("Model", &piece.gltf, "terrain.gltf", "model/gltf+json")
                .await?;
            self.mesh_id(&model).await
        })
        .await
    }

    /// How many assets this uploader has created (see `Report::uploaded`).
    #[cfg(test)]
    pub(crate) fn uploads(&self) -> usize {
        self.uploaded.load(Ordering::Relaxed)
    }

    /// The mesh id of a glTF uploaded before, as a singleton or in a batch.
    pub(crate) async fn remembered_mesh(&self, gltf: &[u8]) -> Option<String> {
        self.remembered_id(&content_key(gltf)).await
    }

    /// Remember the mesh id a batch got, so later singleton uploads and other
    /// batches can reuse it instead of asking Roblox for it again.
    pub(crate) async fn remember_mesh(&self, gltf: &[u8], id: &str) {
        self.remember_id(&content_key(gltf), id).await;
    }

    /// `make`'s result for these bytes, remembered across uploads.
    async fn cached<F, Fut, E>(&self, bytes: &[u8], make: F) -> Result<String, E>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<String, E>>,
    {
        self.remembered(&content_key(bytes), make).await
    }

    /// `make`'s result under `key` (a file name), remembered across uploads.
    pub(crate) async fn remembered<F, Fut, E>(&self, key: &str, make: F) -> Result<String, E>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<String, E>>,
    {
        if let Some(id) = self.remembered_id(key).await {
            return Ok(id);
        }
        let id = make().await?;
        self.remember_id(key, &id).await;
        Ok(id)
    }

    /// Where a validated cache key is stored. Keys come from content hashes
    /// and numeric asset ids; never let one escape the creator namespace.
    fn cache_path(&self, key: &str, extension: &str) -> Option<PathBuf> {
        let safe = !key.is_empty()
            && key.len() <= 128
            && !key.contains("..")
            && key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
        safe.then(|| self.cache.join(format!("{key}.{extension}")))
    }

    /// A mesh id already remembered under `key`, if it is still valid.
    pub(crate) async fn remembered_id(&self, key: &str) -> Option<String> {
        read_cached_id(&self.cache_path(key, "id")?).await
    }

    /// A versioned label -> mesh-id map, but only when its schema and exact
    /// expected label set still match this merged glTF.
    async fn remembered_model_meshes(&self, key: &str, labels: &[String]) -> Option<Vec<String>> {
        let path = self.cache_path(key, "json")?;
        let bytes = tokio::fs::read(&path).await.ok()?;
        let cache: Value = serde_json::from_slice(&bytes).ok()?;
        if cache["version"].as_u64() != Some(MODEL_CACHE_VERSION) {
            return None;
        }
        let meshes = cache["meshes"].as_object()?;
        if meshes.len() != labels.len() {
            return None;
        }
        let mut ids = Vec::with_capacity(labels.len());
        for label in labels {
            let id = meshes.get(label)?.as_str()?;
            if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            ids.push(id.to_string());
        }
        Some(ids)
    }

    /// Remember a successful result. A validated entry already in the shared
    /// cache wins: an identical upload by another session must not overwrite
    /// it, and a killed child can never leave a truncated id behind.
    pub(crate) async fn remember_id(&self, key: &str, id: &str) {
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
            return;
        }
        let Some(path) = self.cache_path(key, "id") else {
            return;
        };
        // Keep another session's validated id; discard only an entry that
        // cannot be a Roblox asset id (e.g. a child killed mid-write).
        if read_cached_id(&path).await.is_some() {
            return;
        }
        let _ = tokio::fs::remove_file(&path).await;
        let _ = crate::storage::write_cache_if_absent(&path, id.as_bytes()).await;
    }

    /// Public metadata deliberately contains no map name, source filename,
    /// project name or user-derived label. Roblox still shows the creator.
    fn asset_request(&self, kind: &str) -> Value {
        json!({
            "assetType": kind,
            "displayName": kind,
            "description": "",
            "creationContext": self.creator.creation_context(),
        })
    }

    /// Create an asset once, then wait until Roblox has processed it.
    ///
    /// Roblox documents no idempotency guarantee: a POST that is rate-limited,
    /// refused, times out or returns a malformed reply may still have created
    /// an asset. Nothing here sends a second create — a known operation id is
    /// only polled (see [`Uploader::finish`]).
    async fn upload(
        &self,
        kind: &str,
        bytes: &[u8],
        file: &str,
        mime: &str,
    ) -> Result<String, CreateError> {
        let meta = self.asset_request(kind).to_string();
        let _slot = self
            .slots
            .acquire()
            .await
            .map_err(|e| CreateError::new(CreateFailure::Preflight, e.to_string()))?;
        let part = Part::bytes(bytes.to_vec())
            .file_name(file.to_string())
            .mime_str(mime)
            .map_err(|e| CreateError::new(CreateFailure::Preflight, e.to_string()))?;
        let form = Form::new().text("request", meta).part("fileContent", part);
        let turn = self.creates.turn().await;
        let sent = self
            .api_client
            .post(format!("{}{UPLOADS}", self.api))
            .header("x-api-key", &self.key)
            .multipart(form)
            .send()
            .await;
        let response = match sent {
            Ok(response) => response,
            // Dispatched: a dropped connection or timeout is not proof that
            // Roblox didn't create the asset, so there is no retry.
            Err(_) => {
                return Err(CreateError::new(
                    CreateFailure::Dispatched,
                    "upload: request failed",
                ))
            }
        };
        // A 429 still paces later requests (see `Pace`); it is not a retry.
        turn.saw(&response);
        let status = response.status();
        if !status.is_success() {
            let hint = if status == StatusCode::FORBIDDEN || status == StatusCode::UNAUTHORIZED {
                " (does ROBLOX_API_KEY have the Assets write permission?)"
            } else {
                ""
            };
            // 3xx, 4xx (including 429) and 5xx are all dispatched POSTs.
            return Err(CreateError::new(
                CreateFailure::Dispatched,
                format!("upload: HTTP {status}{hint}"),
            ));
        }
        let body = response.text().await.unwrap_or_default();
        let reply: Value = serde_json::from_str(&body)
            .map_err(|_| CreateError::new(CreateFailure::Dispatched, "upload: invalid response"))?;
        let operation = reply["operationId"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| {
                CreateError::new(CreateFailure::Dispatched, "upload: no operation id")
            })?;
        self.finish(&operation).await
    }

    /// Poll an operation whose id we already have. Never sends a create.
    async fn finish(&self, operation: &str) -> Result<String, CreateError> {
        let accepted = |message: String| CreateError::new(CreateFailure::Dispatched, message);
        let deadline = tokio::time::Instant::now() + PROCESSING;
        tokio::time::sleep(FIRST_CHECK).await;
        loop {
            let body = self
                .get(
                    &format!("{OPERATIONS}/{operation}"),
                    &self.checks,
                    operation,
                )
                .await
                .map_err(accepted)?;
            let reply: Value = serde_json::from_slice(&body)
                .map_err(|_| accepted("upload: invalid operation response".into()))?;
            if reply["done"] == true {
                if reply.get("error").is_some() {
                    return Err(accepted("upload failed: Roblox returned an error".into()));
                }
                let response = &reply["response"];
                // "Rejected", or "MODERATION_STATE_REJECTED" as the docs have it.
                let state = response["moderationResult"]["moderationState"]
                    .as_str()
                    .unwrap_or_default()
                    .to_ascii_uppercase();
                if state.ends_with("REJECTED") {
                    return Err(accepted("upload rejected by moderation".into()));
                }
                let id = response["assetId"]
                    .as_str()
                    .map(str::to_string)
                    .ok_or_else(|| accepted("upload: no asset id".into()))?;
                self.uploaded.fetch_add(1, Ordering::Relaxed);
                if state.ends_with("REVIEWING") {
                    self.reviewing.fetch_add(1, Ordering::Relaxed);
                }
                return Ok(id);
            }
            if tokio::time::Instant::now() > deadline {
                return Err(accepted(
                    "upload: Roblox took too long to process it".into(),
                ));
            }
            tokio::time::sleep(CHECK_EVERY).await;
        }
    }

    /// The mesh id in a model made from an uploaded glTF. The model id is
    /// already known here, so any failure is post-create: no re-POST.
    async fn mesh_id(&self, model: &str) -> Result<String, CreateError> {
        let doc = self.model_document(model).await?;
        let id = doc
            .nodes_in_order()
            .filter(|n| n.class == "MeshPart")
            .find_map(node_mesh_id)
            .ok_or_else(|| {
                CreateError::new(
                    CreateFailure::Dispatched,
                    format!("model {model}: no mesh in it"),
                )
            })?;
        Ok(id)
    }

    /// Download and parse a model once. Both singleton and batch extraction
    /// share this path, including the newer MeshContent property.
    async fn model_document(&self, model: &str) -> Result<rbx_map::Document, CreateError> {
        let bytes = self
            .download(model)
            .await
            .map_err(|e| CreateError::new(CreateFailure::Dispatched, e))?;
        rbx_map::read_place(&bytes)
            .map_err(|e| CreateError::new(CreateFailure::Dispatched, format!("model {model}: {e}")))
    }
}

/// The first numeric mesh asset id in the legacy or current property spelling.
/// Legacy `MeshId`/`MeshID` strings remain supported; newer imports put a
/// Content URI in `MeshContent`.
fn node_mesh_id(node: &rbx_map::Node) -> Option<String> {
    ["MeshId", "MeshID", "MeshContent"].iter().find_map(|name| {
        node.props
            .get(name)
            .and_then(rbx_map::Value::as_str)
            .and_then(rbx_map::unions::asset_id)
    })
}

/// Map every MeshPart to the exact expected label on one of its ancestors.
/// MeshPart names are internal mesh names and need not be unique, while mesh
/// asset ids may be deduplicated by Roblox and therefore need not be unique.
fn map_model_mesh_ids(
    doc: &rbx_map::Document,
    labels: &[String],
) -> Result<Vec<(String, String)>, String> {
    let expected: HashSet<&str> = labels.iter().map(String::as_str).collect();
    let mut found: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut parts = 0usize;
    for node in doc.nodes_in_order().filter(|n| n.class == "MeshPart") {
        parts += 1;
        let id = node_mesh_id(node).ok_or_else(|| "MeshPart has no mesh asset id".to_string())?;
        let mut parent = node.parent;
        let mut label = None;
        let mut steps = 0usize;
        while let Some(referent) = parent {
            if steps > doc.nodes.len() {
                return Err("cycle in MeshPart ancestors".into());
            }
            let ancestor = doc
                .nodes
                .get(&referent)
                .ok_or_else(|| "MeshPart ancestor is missing".to_string())?;
            let name = ancestor.props.get("Name").and_then(rbx_map::Value::as_str);
            if name.is_some_and(|name| expected.contains(name)) {
                if label.is_some() {
                    return Err("MeshPart has more than one expected label ancestor".into());
                }
                label = name.map(str::to_string);
            }
            parent = ancestor.parent;
            steps += 1;
        }
        let label = label.ok_or_else(|| "MeshPart has no expected label ancestor".to_string())?;
        found.entry(label).or_default().push(id);
    }
    if parts != labels.len() {
        return Err(format!(
            "expected {} MeshParts, found {parts}",
            labels.len()
        ));
    }
    labels
        .iter()
        .map(|label| {
            let ids = found
                .get(label)
                .filter(|ids| ids.len() == 1)
                .ok_or_else(|| format!("expected exactly one MeshPart for label {label}"))?;
            Ok((label.clone(), ids[0].clone()))
        })
        .collect()
}

/// The cache key of an asset's exact bytes (the singleton cache scheme).
pub(crate) fn content_key(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Triangle count of a compact single-mesh glTF, used to size Model batches.
pub(crate) fn gltf_triangles(gltf: &[u8]) -> Result<usize, String> {
    let doc: Value = serde_json::from_slice(gltf).map_err(|e| e.to_string())?;
    let index = gltf_usize(&doc["meshes"][0]["primitives"][0]["indices"], "primitive indices")?;
    let count = gltf_usize(&doc["accessors"][index]["count"], "index count")?;
    if count == 0 || count % 3 != 0 {
        return Err("glTF indices do not form whole triangles".into());
    }
    Ok(count / 3)
}

fn gltf_object<'a>(value: &'a Value, what: &str) -> Result<&'a Map<String, Value>, String> {
    value
        .as_object()
        .ok_or_else(|| format!("{what}: expected an object"))
}

fn gltf_array<'a>(value: &'a Value, what: &str) -> Result<&'a Vec<Value>, String> {
    value
        .as_array()
        .ok_or_else(|| format!("{what}: expected an array"))
}

fn gltf_usize(value: &Value, what: &str) -> Result<usize, String> {
    value
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| format!("{what}: expected a non-negative integer"))
}

fn gltf_string<'a>(value: &'a Value, what: &str) -> Result<&'a str, String> {
    value
        .as_str()
        .ok_or_else(|| format!("{what}: expected a string"))
}

fn only_gltf_keys(object: &Map<String, Value>, allowed: &[&str], what: &str) -> Result<(), String> {
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(format!("{what}: unsupported field"));
    }
    Ok(())
}

fn component_size(component_type: usize) -> Option<usize> {
    match component_type {
        5120 | 5121 => Some(1),
        5122 | 5123 => Some(2),
        5125 | 5126 => Some(4),
        _ => None,
    }
}

fn type_components(accessor_type: &str) -> Option<usize> {
    match accessor_type {
        "SCALAR" => Some(1),
        "VEC2" => Some(2),
        "VEC3" => Some(3),
        "VEC4" => Some(4),
        "MAT2" => Some(4),
        "MAT3" => Some(9),
        "MAT4" => Some(16),
        _ => None,
    }
}

/// Merge only the compact, single-mesh glTF shape emitted by
/// `double_sided_gltf`. Each mesh keeps its own POSITION accessor, so indices
/// remain local and must never be shifted by earlier meshes' vertex counts.
fn merge_model_gltfs(inputs: &[(String, Vec<u8>)]) -> Result<Vec<u8>, String> {
    if inputs.is_empty() {
        return Err("empty mesh batch".into());
    }
    let mut labels = BTreeSet::new();
    for (label, _) in inputs {
        if label.trim().is_empty() {
            return Err("empty mesh label".into());
        }
        if !labels.insert(label.as_str()) {
            return Err("duplicate mesh label".into());
        }
    }

    let mut combined = Vec::new();
    let mut out_views = Vec::new();
    let mut out_accessors = Vec::new();
    let mut out_meshes = Vec::new();
    let mut out_nodes = vec![json!({"name": "Batch", "children": []})];
    let mut children = Vec::new();
    let mut triangles = 0usize;

    for (index, (label, bytes)) in inputs.iter().enumerate() {
        if bytes.len() > MODEL_BATCH_BYTES {
            return Err(format!("glTF input {index}: file is too large for a batch"));
        }
        let merged = (|| -> Result<(), String> {
            let doc: Value =
                serde_json::from_slice(bytes).map_err(|_| "invalid glTF JSON".to_string())?;
            let root = gltf_object(&doc, "glTF")?;
            only_gltf_keys(
                root,
                &[
                    "asset",
                    "scene",
                    "scenes",
                    "nodes",
                    "meshes",
                    "buffers",
                    "bufferViews",
                    "accessors",
                ],
                "glTF",
            )?;

            let asset = gltf_object(root.get("asset").ok_or("glTF: no asset")?, "asset")?;
            only_gltf_keys(asset, &["version"], "asset")?;
            let version = gltf_string(
                asset.get("version").ok_or("asset: no version")?,
                "asset version",
            )?;
            if !version.starts_with("2.") {
                return Err("expected glTF 2.x".into());
            }
            if gltf_usize(root.get("scene").ok_or("glTF: no scene")?, "scene")? != 0 {
                return Err("expected scene 0".into());
            }
            let scenes = gltf_array(root.get("scenes").ok_or("glTF: no scenes")?, "scenes")?;
            if scenes.len() != 1 {
                return Err("expected one scene".into());
            }
            let scene = gltf_object(&scenes[0], "scene")?;
            only_gltf_keys(scene, &["nodes"], "scene")?;
            let roots = gltf_array(scene.get("nodes").ok_or("scene: no nodes")?, "scene nodes")?;
            if roots.len() != 1 || gltf_usize(&roots[0], "scene root")? != 0 {
                return Err("expected one root node".into());
            }

            let nodes = gltf_array(root.get("nodes").ok_or("glTF: no nodes")?, "nodes")?;
            let meshes = gltf_array(root.get("meshes").ok_or("glTF: no meshes")?, "meshes")?;
            if nodes.len() != 1 || meshes.len() != 1 {
                return Err("expected one root node and one mesh".into());
            }
            let node = gltf_object(&nodes[0], "node")?;
            only_gltf_keys(node, &["mesh", "name"], "node")?;
            if gltf_usize(node.get("mesh").ok_or("node: no mesh")?, "node mesh")? != 0 {
                return Err("expected node mesh 0".into());
            }
            let mesh = gltf_object(&meshes[0], "mesh")?;
            only_gltf_keys(mesh, &["name", "primitives"], "mesh")?;
            let primitives = gltf_array(
                mesh.get("primitives").ok_or("mesh: no primitives")?,
                "mesh primitives",
            )?;
            if primitives.len() != 1 {
                return Err("expected one primitive".into());
            }
            let primitive = gltf_object(&primitives[0], "primitive")?;
            only_gltf_keys(primitive, &["attributes", "indices"], "primitive")?;
            let attributes = gltf_object(
                primitive
                    .get("attributes")
                    .ok_or("primitive: no attributes")?,
                "primitive attributes",
            )?;
            only_gltf_keys(
                attributes,
                &["POSITION", "NORMAL", "TEXCOORD_0"],
                "primitive attributes",
            )?;
            if attributes.len() != 3 {
                return Err("expected POSITION, NORMAL and TEXCOORD_0".into());
            }

            let buffers = gltf_array(root.get("buffers").ok_or("glTF: no buffers")?, "buffers")?;
            if buffers.len() != 1 {
                return Err("expected one embedded buffer".into());
            }
            let buffer = gltf_object(&buffers[0], "buffer")?;
            only_gltf_keys(buffer, &["byteLength", "uri"], "buffer")?;
            let byte_length = gltf_usize(
                buffer.get("byteLength").ok_or("buffer: no byteLength")?,
                "buffer byteLength",
            )?;
            let uri = gltf_string(buffer.get("uri").ok_or("buffer: no uri")?, "buffer uri")?;
            let encoded = uri
                .strip_prefix("data:application/octet-stream;base64,")
                .ok_or("external buffers are unsupported")?;
            let decoded = BASE64
                .decode(encoded)
                .map_err(|_| "invalid embedded buffer".to_string())?;
            if decoded.len() < byte_length {
                return Err("buffer is shorter than byteLength".into());
            }
            let data = &decoded[..byte_length];

            let views = gltf_array(
                root.get("bufferViews").ok_or("glTF: no bufferViews")?,
                "bufferViews",
            )?;
            let accessors = gltf_array(
                root.get("accessors").ok_or("glTF: no accessors")?,
                "accessors",
            )?;
            let view_base = out_views.len();
            let buffer_base = combined
                .len()
                .checked_add(3)
                .map(|n| n & !3)
                .ok_or("merged buffer offset overflow")?;
            if buffer_base
                .checked_add(data.len())
                .is_none_or(|n| n > MODEL_BATCH_BYTES)
            {
                return Err("merged buffer is too large".into());
            }
            combined.resize(buffer_base, 0);
            combined.extend_from_slice(data);

            for old_view in views {
                let view = gltf_object(old_view, "bufferView")?;
                only_gltf_keys(view, &["buffer", "byteOffset", "byteLength"], "bufferView")?;
                if gltf_usize(
                    view.get("buffer").ok_or("bufferView: no buffer")?,
                    "bufferView buffer",
                )? != 0
                {
                    return Err("bufferView points outside its buffer".into());
                }
                let offset = match view.get("byteOffset") {
                    Some(value) => gltf_usize(value, "bufferView byteOffset")?,
                    None => 0,
                };
                let length = gltf_usize(
                    view.get("byteLength").ok_or("bufferView: no byteLength")?,
                    "bufferView byteLength",
                )?;
                let end = offset
                    .checked_add(length)
                    .ok_or("bufferView bounds overflow")?;
                if end > data.len() {
                    return Err("bufferView is outside its buffer".into());
                }
                let new_offset = buffer_base
                    .checked_add(offset)
                    .ok_or("merged bufferView offset overflow")?;
                if new_offset % 4 != 0 {
                    return Err("merged bufferView is not 4-byte aligned".into());
                }
                let mut merged_view = view.clone();
                merged_view.insert("buffer".into(), json!(0));
                merged_view.insert("byteOffset".into(), json!(new_offset));
                out_views.push(Value::Object(merged_view));
            }

            let accessor_base = out_accessors.len();
            for old_accessor in accessors {
                let accessor = gltf_object(old_accessor, "accessor")?;
                only_gltf_keys(
                    accessor,
                    &[
                        "bufferView",
                        "byteOffset",
                        "componentType",
                        "count",
                        "type",
                        "min",
                        "max",
                    ],
                    "accessor",
                )?;
                let view_index = gltf_usize(
                    accessor
                        .get("bufferView")
                        .ok_or("accessor: no bufferView")?,
                    "accessor bufferView",
                )?;
                let view = views
                    .get(view_index)
                    .ok_or("accessor points outside bufferViews")?;
                let view = gltf_object(view, "accessor bufferView")?;
                let view_offset = match view.get("byteOffset") {
                    Some(value) => gltf_usize(value, "bufferView byteOffset")?,
                    None => 0,
                };
                let view_length = gltf_usize(
                    view.get("byteLength").ok_or("bufferView: no byteLength")?,
                    "bufferView byteLength",
                )?;
                let component_type = gltf_usize(
                    accessor
                        .get("componentType")
                        .ok_or("accessor: no componentType")?,
                    "accessor componentType",
                )?;
                let size =
                    component_size(component_type).ok_or("unsupported accessor componentType")?;
                let accessor_type = gltf_string(
                    accessor.get("type").ok_or("accessor: no type")?,
                    "accessor type",
                )?;
                let components =
                    type_components(accessor_type).ok_or("unsupported accessor type")?;
                let count = gltf_usize(
                    accessor.get("count").ok_or("accessor: no count")?,
                    "accessor count",
                )?;
                if count == 0 {
                    return Err("accessor has no values".into());
                }
                let offset = match accessor.get("byteOffset") {
                    Some(value) => gltf_usize(value, "accessor byteOffset")?,
                    None => 0,
                };
                let start = view_offset
                    .checked_add(offset)
                    .ok_or("accessor offset overflow")?;
                if start % size != 0 {
                    return Err("accessor is not component-aligned".into());
                }
                let length = count
                    .checked_mul(components)
                    .and_then(|n| n.checked_mul(size))
                    .ok_or("accessor length overflow")?;
                let end = start
                    .checked_add(length)
                    .ok_or("accessor bounds overflow")?;
                if end > view_offset.saturating_add(view_length) || end > data.len() {
                    return Err("accessor is outside its bufferView".into());
                }
                for bound in ["min", "max"] {
                    if let Some(value) = accessor.get(bound) {
                        let values = gltf_array(value, "accessor bounds")?;
                        if values.len() != components
                            || values.iter().any(|value| !value.is_number())
                        {
                            return Err("invalid accessor bounds".into());
                        }
                    }
                }
                let mut merged_accessor = accessor.clone();
                merged_accessor.insert("bufferView".into(), json!(view_base + view_index));
                out_accessors.push(Value::Object(merged_accessor));
            }

            let remap = |reference: &Value| -> Result<usize, String> {
                let old = gltf_usize(reference, "accessor reference")?;
                if old >= accessors.len() {
                    return Err("accessor reference is out of range".into());
                }
                Ok(accessor_base + old)
            };
            let position_old = gltf_usize(
                attributes.get("POSITION").ok_or("primitive: no POSITION")?,
                "POSITION accessor",
            )?;
            let normal_old = gltf_usize(
                attributes.get("NORMAL").ok_or("primitive: no NORMAL")?,
                "NORMAL accessor",
            )?;
            let uv_old = gltf_usize(
                attributes
                    .get("TEXCOORD_0")
                    .ok_or("primitive: no TEXCOORD_0")?,
                "TEXCOORD_0 accessor",
            )?;
            let indices_old = gltf_usize(
                primitive.get("indices").ok_or("primitive: no indices")?,
                "indices accessor",
            )?;
            for (reference, name, component_type, accessor_type) in [
                (position_old, "POSITION", 5126, "VEC3"),
                (normal_old, "NORMAL", 5126, "VEC3"),
                (uv_old, "TEXCOORD_0", 5126, "VEC2"),
                (indices_old, "indices", 5125, "SCALAR"),
            ] {
                let accessor = accessors
                    .get(reference)
                    .ok_or("accessor reference is out of range")?;
                let accessor = gltf_object(accessor, name)?;
                if gltf_usize(&accessor["componentType"], "componentType")? != component_type
                    || gltf_string(&accessor["type"], "accessor type")? != accessor_type
                {
                    return Err(format!("unexpected {name} accessor type"));
                }
            }
            let position = gltf_object(&accessors[position_old], "POSITION accessor")?;
            let normals = gltf_object(&accessors[normal_old], "NORMAL accessor")?;
            let uvs = gltf_object(&accessors[uv_old], "TEXCOORD_0 accessor")?;
            let indices = gltf_object(&accessors[indices_old], "indices accessor")?;
            let vertex_count = gltf_usize(&position["count"], "POSITION count")?;
            if gltf_usize(&normals["count"], "NORMAL count")? != vertex_count
                || gltf_usize(&uvs["count"], "TEXCOORD_0 count")? != vertex_count
            {
                return Err("primitive attribute counts differ".into());
            }
            let index_count = gltf_usize(&indices["count"], "indices count")?;
            if index_count == 0 || index_count % 3 != 0 {
                return Err("indices do not form whole triangles".into());
            }
            triangles = triangles
                .checked_add(index_count / 3)
                .ok_or("triangle count overflow")?;
            if triangles > MODEL_BATCH_TRIANGLES {
                return Err("mesh batch has too many triangles".into());
            }

            // Every index was validated against the accessor bounds above;
            // check its value against this mesh's own POSITION count.
            let index_view = gltf_object(
                &views[gltf_usize(&indices["bufferView"], "indices bufferView")?],
                "indices bufferView",
            )?;
            let view_offset = match index_view.get("byteOffset") {
                Some(value) => gltf_usize(value, "bufferView byteOffset")?,
                None => 0,
            };
            let index_offset = match indices.get("byteOffset") {
                Some(value) => gltf_usize(value, "accessor byteOffset")?,
                None => 0,
            };
            let start = view_offset
                .checked_add(index_offset)
                .ok_or("indices offset overflow")?;
            let end = start
                .checked_add(
                    index_count
                        .checked_mul(4)
                        .ok_or("indices length overflow")?,
                )
                .ok_or("indices bounds overflow")?;
            let index_bytes = data
                .get(start..end)
                .ok_or("indices are outside the buffer")?;
            if index_bytes
                .as_chunks::<4>()
                .0
                .iter()
                .any(|chunk| u32::from_le_bytes(*chunk) as usize >= vertex_count)
            {
                return Err("index points past POSITION count".into());
            }

            let mut merged_attributes = Map::new();
            merged_attributes.insert("POSITION".into(), json!(remap(&attributes["POSITION"])?));
            merged_attributes.insert("NORMAL".into(), json!(remap(&attributes["NORMAL"])?));
            merged_attributes.insert(
                "TEXCOORD_0".into(),
                json!(remap(&attributes["TEXCOORD_0"])?),
            );
            let mut merged_primitive = primitive.clone();
            merged_primitive.insert("attributes".into(), Value::Object(merged_attributes));
            merged_primitive.insert("indices".into(), json!(remap(&primitive["indices"])?));
            let mut merged_mesh = mesh.clone();
            merged_mesh.insert("name".into(), json!(format!("scprp_mesh_{index:03}")));
            merged_mesh.insert("primitives".into(), json!([merged_primitive]));
            out_meshes.push(Value::Object(merged_mesh));

            let mut merged_node = node.clone();
            merged_node.insert("name".into(), json!(label));
            merged_node.insert("mesh".into(), json!(out_meshes.len() - 1));
            children.push(out_nodes.len());
            out_nodes.push(Value::Object(merged_node));
            Ok(())
        })();
        merged.map_err(|error| format!("glTF input {index}: {error}"))?;
    }

    out_nodes[0]["children"] = json!(children);
    let document = json!({
        "asset": {"version": "2.0"},
        "scene": 0,
        "scenes": [{"nodes": [0]}],
        "nodes": out_nodes,
        "meshes": out_meshes,
        "buffers": [{
            "byteLength": combined.len(),
            "uri": format!("data:application/octet-stream;base64,{}", BASE64.encode(&combined)),
        }],
        "bufferViews": out_views,
        "accessors": out_accessors,
    });
    let bytes = serde_json::to_vec(&document).map_err(|e| e.to_string())?;
    if bytes.len() > MODEL_BATCH_BYTES {
        return Err("merged glTF is too large for a batch".into());
    }
    Ok(bytes)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use axum::body::Bytes;
    use axum::extract::{Path, State};
    use axum::http::{HeaderMap, StatusCode as Code};
    use axum::response::IntoResponse;
    use axum::routing::{get, post};
    use std::collections::HashMap;
    use std::sync::atomic::AtomicBool;
    use std::sync::Mutex;
    use tokio::net::TcpListener;
    use tokio::time::Instant;

    /// A stand-in for Open Cloud: uploads limited to `limit` a second (as
    /// Roblox says it: `x-ratelimit-*` headers, 429 and `Retry-After` past
    /// it), each processed after `PROCESS`.
    pub(crate) struct Mock {
        pub(crate) base: Mutex<String>,
        limit: u32,
        window: Mutex<(Instant, u32)>,
        created: Mutex<HashMap<String, Instant>>,
        next: AtomicUsize,
        create_attempts: AtomicUsize,
        failed_creates: AtomicUsize,
        fail_next_create: AtomicBool,
        /// One-shot status for a create (e.g. 500, or 429 with no retry).
        next_failure_status: Mutex<Option<u16>>,
        /// Make a processed operation answer with a moderation rejection.
        reject_moderation: AtomicBool,
        limited: AtomicUsize,
        introspections: AtomicUsize,
        failure_body: Mutex<Option<String>>,
        next_failure_body: Mutex<Option<String>>,
        gltfs: Mutex<HashMap<String, Value>>,
        pub(crate) source_downloads: AtomicUsize,
        model_downloads: AtomicUsize,
        fail_next_model_file: AtomicBool,
        pub(crate) uploads_active: AtomicUsize,
        pub(crate) uploads_peak: AtomicUsize,
        pub(crate) uploads_done: AtomicUsize,
        pub(crate) processing_held: AtomicBool,
        bad_meshes: Mutex<HashMap<String, String>>,
    }

    const PROCESS: Duration = Duration::from_millis(300);

    async fn introspect(State(mock): State<Arc<Mock>>) -> String {
        mock.introspections.fetch_add(1, Ordering::Relaxed);
        json!({ "authorizedUserId": 1 }).to_string()
    }

    async fn create(State(mock): State<Arc<Mock>>, body: Bytes) -> impl IntoResponse {
        mock.create_attempts.fetch_add(1, Ordering::Relaxed);
        if let Some(status) = mock.next_failure_status.lock().unwrap().take() {
            mock.failed_creates.fetch_add(1, Ordering::Relaxed);
            return (Code::from_u16(status).unwrap(), String::new()).into_response();
        }
        if mock.fail_next_create.swap(false, Ordering::Relaxed) {
            mock.failed_creates.fetch_add(1, Ordering::Relaxed);
            return (Code::BAD_REQUEST, "batch rejected").into_response();
        }
        // A one-shot failure, so a batch can be refused while the singleton
        // uploads it falls back to still succeed.
        if let Some(body) = mock.next_failure_body.lock().unwrap().take() {
            mock.failed_creates.fetch_add(1, Ordering::Relaxed);
            return (Code::BAD_REQUEST, body).into_response();
        }
        if let Some(body) = mock.failure_body.lock().unwrap().clone() {
            return (Code::BAD_REQUEST, body).into_response();
        }
        let now = Instant::now();
        let (count, left_secs) = {
            let mut w = mock.window.lock().unwrap();
            if now.duration_since(w.0) >= Duration::from_secs(1) {
                *w = (now, 0);
            }
            w.1 += 1;
            (w.1, 1.0 - now.duration_since(w.0).as_secs_f64())
        };
        let mut headers = HeaderMap::new();
        headers.insert("x-ratelimit-limit", mock.limit.into());
        headers.insert(
            "x-ratelimit-remaining",
            mock.limit.saturating_sub(count).into(),
        );
        headers.insert(
            "x-ratelimit-reset",
            format!("{left_secs:.3}").parse().unwrap(),
        );
        if count > mock.limit {
            mock.limited.fetch_add(1, Ordering::Relaxed);
            headers.insert("retry-after", 1.into());
            return (Code::TOO_MANY_REQUESTS, headers, String::new()).into_response();
        }
        let id = mock.next.fetch_add(1, Ordering::Relaxed) + 1000;
        mock.created.lock().unwrap().insert(id.to_string(), now);
        if let Some(file) = multipart_file(&body) {
            if let Ok(gltf) = serde_json::from_slice::<Value>(file) {
                mock.gltfs.lock().unwrap().insert(id.to_string(), gltf);
            }
        }
        let active = mock.uploads_active.fetch_add(1, Ordering::Relaxed) + 1;
        mock.uploads_peak.fetch_max(active, Ordering::Relaxed);
        (
            Code::OK,
            headers,
            json!({ "operationId": id.to_string() }).to_string(),
        )
            .into_response()
    }

    async fn operation(State(mock): State<Arc<Mock>>, Path(id): Path<String>) -> String {
        let made = mock.created.lock().unwrap()[&id];
        if mock.processing_held.load(Ordering::Relaxed) || made.elapsed() < PROCESS {
            return json!({ "done": false }).to_string();
        }
        mock.uploads_active.fetch_sub(1, Ordering::Relaxed);
        mock.uploads_done.fetch_add(1, Ordering::Relaxed);
        let state = if mock.reject_moderation.load(Ordering::Relaxed) {
            "REJECTED"
        } else {
            "Approved"
        };
        json!({ "done": true, "response": { "assetId": id, "moderationResult": { "moderationState": state } } }).to_string()
    }

    async fn delivery(State(mock): State<Arc<Mock>>, Path(id): Path<String>) -> String {
        // Open Cloud hands out an HTTPS location and the bot now refuses
        // anything else, so the mock uses its loopback base only because the
        // production download client is swapped for a plain one under `cfg(test)`.
        json!({ "location": format!("{}/file/{id}", mock.base.lock().unwrap()) }).to_string()
    }

    async fn file(State(mock): State<Arc<Mock>>, Path(id): Path<String>) -> impl IntoResponse {
        if let Some(body) = mock.bad_meshes.lock().unwrap().get(&id).cloned() {
            return (Code::BAD_REQUEST, body).into_response();
        }
        if let Some(source) = id.parse::<u64>().ok().filter(|source| *source < 1000) {
            mock.source_downloads.fetch_add(1, Ordering::Relaxed);
            return source_mesh(source).into_response();
        }
        mock.model_downloads.fetch_add(1, Ordering::Relaxed);
        if mock.fail_next_model_file.swap(false, Ordering::Relaxed) {
            return (Code::BAD_REQUEST, "model download failed").into_response();
        }
        let names = mock
            .gltfs
            .lock()
            .unwrap()
            .get(&id)
            .map(model_mesh_names)
            .unwrap_or_default();
        if names.is_empty() {
            return format!(
                r#"<roblox version="4"><Item class="MeshPart" referent="R1"><Properties><Content name="MeshId"><url>rbxassetid://{id}</url></Content></Properties></Item></roblox>"#
            )
            .into_bytes()
            .into_response();
        }
        mock_model(&id, &names).into_response()
    }

    /// Extract the fileContent part without making the test mock depend on a
    /// second multipart parser.
    fn multipart_file(body: &[u8]) -> Option<&[u8]> {
        let marker = b"name=\"fileContent\"";
        let field = body
            .windows(marker.len())
            .position(|window| window == marker)?;
        let headers = body[field..]
            .windows(4)
            .position(|window| window == b"\r\n\r\n")?;
        let start = field + headers + 4;
        let end = body[start..]
            .windows(4)
            .position(|window| window == b"\r\n--")?;
        Some(&body[start..start + end])
    }

    fn model_mesh_names(gltf: &Value) -> Vec<(String, String)> {
        gltf["nodes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|node| {
                let mesh = node["mesh"].as_u64()?;
                let name = gltf["meshes"][mesh as usize]["name"]
                    .as_str()
                    .unwrap_or("Mesh")
                    .to_string();
                let label = node["name"].as_str().unwrap_or("Mesh").to_string();
                Some((label, name))
            })
            .collect()
    }

    fn xml_escape(value: &str) -> String {
        value
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&apos;")
    }

    /// Roblox's imported hierarchy keeps the glTF node label on a child Model
    /// and puts the internal mesh name on the MeshPart.
    fn mock_model(model: &str, names: &[(String, String)]) -> Vec<u8> {
        let mut xml = String::from(
            r#"<roblox version="4"><Item class="Model" referent="R0"><Properties><string name="Name">Model</string></Properties>"#,
        );
        for (index, (label, mesh_name)) in names.iter().enumerate() {
            let mesh_id = model.parse::<u64>().unwrap_or(1000) * 1000 + index as u64 + 1;
            xml.push_str(&format!(
                r#"<Item class="Model" referent="C{index}"><Properties><string name="Name">{}</string></Properties><Item class="MeshPart" referent="M{index}"><Properties><string name="Name">{}</string><Content name="MeshId"><url>rbxassetid://{mesh_id}</url></Content></Properties></Item></Item>"#,
                xml_escape(label),
                xml_escape(mesh_name),
            ));
        }
        xml.push_str("</Item></roblox>");
        xml.into_bytes()
    }

    /// A distinct version 2.00 mesh for each original asset id.
    pub(crate) fn source_mesh(id: u64) -> Vec<u8> {
        let mut b = b"version 2.00\n".to_vec();
        b.extend(12u16.to_le_bytes());
        b.extend([40, 12]);
        b.extend(3u32.to_le_bytes());
        b.extend(1u32.to_le_bytes());
        let width = 2.0 + id as f32 / 10.0;
        for p in [[0.0f32, 0.0, 0.0], [width, 0.0, 0.0], [0.0, 0.0, 2.0]] {
            for x in p {
                b.extend(x.to_le_bytes());
            }
            for x in [0.0f32, 1.0, 0.0, 0.25, 0.75] {
                b.extend(x.to_le_bytes());
            }
            b.extend([0u8; 8]);
        }
        for i in [0u32, 2, 1] {
            b.extend(i.to_le_bytes());
        }
        b
    }

    pub(crate) async fn serve(limit: u32) -> Arc<Mock> {
        let mock = Arc::new(Mock {
            base: Mutex::new(String::new()),
            limit,
            window: Mutex::new((Instant::now(), 0)),
            created: Mutex::new(HashMap::new()),
            next: AtomicUsize::new(0),
            create_attempts: AtomicUsize::new(0),
            failed_creates: AtomicUsize::new(0),
            fail_next_create: AtomicBool::new(false),
            next_failure_status: Mutex::new(None),
            reject_moderation: AtomicBool::new(false),
            limited: AtomicUsize::new(0),
            introspections: AtomicUsize::new(0),
            failure_body: Mutex::new(None),
            next_failure_body: Mutex::new(None),
            gltfs: Mutex::new(HashMap::new()),
            source_downloads: AtomicUsize::new(0),
            model_downloads: AtomicUsize::new(0),
            fail_next_model_file: AtomicBool::new(false),
            uploads_active: AtomicUsize::new(0),
            uploads_peak: AtomicUsize::new(0),
            uploads_done: AtomicUsize::new(0),
            processing_held: AtomicBool::new(false),
            bad_meshes: Mutex::new(HashMap::new()),
        });
        let app = axum::Router::new()
            .route("/api-keys/v1/introspect", post(introspect))
            .route("/assets/v1/assets", post(create))
            .route("/assets/v1/operations/:id", get(operation))
            .route("/asset-delivery-api/v1/assetId/:id", get(delivery))
            .route("/file/:id", get(file))
            // A batch of real terrain pieces is several MB of glTF; axum's
            // 2 MB default would reject it before the mock sees it.
            .layer(axum::extract::DefaultBodyLimit::max(
                64 * 1024 * 1024,
            ))
            .with_state(mock.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        *mock.base.lock().unwrap() = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        mock
    }

    impl Mock {
        pub(crate) fn fail_mesh(&self, id: &str, body: &str) {
            self.bad_meshes
                .lock()
                .unwrap()
                .insert(id.to_string(), body.to_string());
        }

        pub(crate) fn rate_limited(&self) -> usize {
            self.limited.load(Ordering::Relaxed)
        }

        pub(crate) fn created(&self) -> usize {
            self.next.load(Ordering::Relaxed)
        }

        pub(crate) fn create_attempts(&self) -> usize {
            self.create_attempts.load(Ordering::Relaxed)
        }

        pub(crate) fn failed_creates(&self) -> usize {
            self.failed_creates.load(Ordering::Relaxed)
        }

        pub(crate) fn fail_next_create(&self) {
            self.fail_next_create.store(true, Ordering::Relaxed);
        }

        pub(crate) fn fail_next_create_with_body(&self, body: &str) {
            *self.next_failure_body.lock().unwrap() = Some(body.to_string());
        }

        pub(crate) fn fail_next_create_with_status(&self, status: u16) {
            *self.next_failure_status.lock().unwrap() = Some(status);
        }

        pub(crate) fn reject_moderation(&self) {
            self.reject_moderation.store(true, Ordering::Relaxed);
        }

        /// The glTF sent in the asset create that got `id`.
        pub(crate) fn gltf(&self, id: &str) -> Option<Value> {
            self.gltfs.lock().unwrap().get(id).cloned()
        }

        pub(crate) fn model_downloads(&self) -> usize {
            self.model_downloads.load(Ordering::Relaxed)
        }

        pub(crate) fn fail_next_model_file(&self) {
            self.fail_next_model_file.store(true, Ordering::Relaxed);
        }
    }

    pub(crate) fn config(data_dir: PathBuf) -> Config {
        Config {
            discord_token: String::new(),
            public_base_url: String::new(),
            http_bind: String::new(),
            http_max_inflight: 8,
            data_dir: data_dir.clone(),
            asset_cache_dir: data_dir,
            allowed_ips: None,
            trusted_proxies: vec![],
            client_ip_header: String::new(),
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
            roblox_api_key: Some("key".into()),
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

    fn doubled_gltf(id: u64) -> Vec<u8> {
        rbx_map::mesh::double_sided_gltf(&source_mesh(id)).unwrap()
    }

    fn mesh_inputs(count: usize) -> Vec<(String, Vec<u8>)> {
        (1..=count as u64)
            .map(|id| (id.to_string(), doubled_gltf(id)))
            .collect()
    }

    fn embedded_buffer(doc: &Value) -> Vec<u8> {
        let uri = doc["buffers"][0]["uri"].as_str().unwrap();
        BASE64
            .decode(uri.trim_start_matches("data:application/octet-stream;base64,"))
            .unwrap()
    }

    /// Models a fresh upload needs for the unpainted pieces (one per batch,
    /// with an oversized piece taking a singleton of its own).
    fn expected_model_uploads(pieces: &[MeshPiece]) -> usize {
        let (mut models, mut items, mut bytes, mut triangles) = (0, 0usize, 0usize, 0usize);
        for piece in pieces.iter().filter(|p| p.texture.is_none()) {
            if piece.gltf.len() > MODEL_BATCH_BYTES || piece.triangles > MODEL_BATCH_TRIANGLES {
                models += 1;
                continue;
            }
            if items > 0
                && (items >= MODEL_BATCH_ITEMS
                    || bytes.saturating_add(piece.gltf.len()) > MODEL_BATCH_BYTES
                    || triangles.saturating_add(piece.triangles) > MODEL_BATCH_TRIANGLES)
            {
                items = 0;
                bytes = 0;
                triangles = 0;
            }
            if items == 0 {
                models += 1;
            }
            items += 1;
            bytes += piece.gltf.len();
            triangles += piece.triangles;
        }
        models
    }

    #[test]
    fn fallback_tiles_keep_home_and_failed_neighbours_but_skip_ok_only() {
        let piece = |home: Vec<[i64; 3]>, tiles: Vec<[i64; 3]>| MeshPiece {
            material: 2,
            center: [0.0; 3],
            size: [1.0; 3],
            triangles: 1,
            gltf: Vec::new(),
            texture: None,
            home_tiles: home,
            tiles,
        };
        // `a` and `b` failed; `ok` uploaded. `a` reaches into `b`'s home and
        // into `ok`'s home; `b` reaches into `ok`'s home as well.
        let a = piece(vec![[0, 0, 0]], vec![[0, 0, 0], [1, 0, 0], [2, 0, 0]]);
        let b = piece(vec![[1, 0, 0]], vec![[1, 0, 0], [2, 0, 0]]);
        let ok = piece(vec![[2, 0, 0]], vec![[2, 0, 0], [3, 0, 0]]);
        let failed = vec![(0, a), (1, b)];
        let ok_home: HashSet<[i64; 3]> = ok.home_tiles.iter().copied().collect();
        assert_eq!(fallback_tiles(&failed, &ok_home), vec![[0, 0, 0], [1, 0, 0]]);

        // A tile an uploaded piece also owns stays, because a failed piece
        // still needs ground there: it isn't an only-successful tile.
        let ok_too = piece(vec![[0, 0, 0]], vec![[0, 0, 0]]);
        let ok_home: HashSet<[i64; 3]> = [ok, ok_too].iter().flat_map(|p| p.home_tiles.iter().copied()).collect();
        assert_eq!(fallback_tiles(&failed, &ok_home), vec![[0, 0, 0], [1, 0, 0]]);
    }

    #[test]
    fn real_terrain_fallback_skips_tiles_only_successful_pieces_draw() {
        let terrain = Terrain::test_ground(10, 32);
        for layout in [Pieces::Wide, Pieces::Small] {
            let (pieces, _) = terrain.shapes(layout, Default::default(), Textures::Roblox);
            // Every third piece fails; the rest upload.
            let failed: Vec<(usize, MeshPiece)> = pieces
                .iter()
                .enumerate()
                .filter(|(i, _)| i % 3 == 0)
                .map(|(i, p)| (i, p.clone()))
                .collect();
            let ok_home: HashSet<[i64; 3]> = pieces
                .iter()
                .enumerate()
                .filter(|(i, _)| i % 3 != 0)
                .flat_map(|(_, p)| p.home_tiles.iter().copied())
                .collect();
            let failed_home: HashSet<[i64; 3]> = failed
                .iter()
                .flat_map(|(_, p)| p.home_tiles.iter().copied())
                .collect();
            let old: HashSet<[i64; 3]> = failed.iter().flat_map(|(_, p)| p.tiles.iter().copied()).collect();
            let new: HashSet<[i64; 3]> = fallback_tiles(&failed, &ok_home).into_iter().collect();
            let ok_only: HashSet<[i64; 3]> = ok_home.difference(&failed_home).copied().collect();

            // The old whole-tile fallback really would have covered meshes
            // that uploaded (the reviewer's concern), and the fix removes
            // every one of those tiles.
            assert!(old.iter().any(|t| ok_only.contains(t)), "{layout:?}: nothing to fix");
            assert!(new.iter().all(|t| !ok_only.contains(t)), "{layout:?}: blocks over a successful mesh");
            // Every failed piece's own tiles still get fallback ground.
            assert!(failed_home.is_subset(&new), "{layout:?}: lost a failed piece's home tile");
        }
    }

    #[test]
    fn side64_fallback_blocks_stay_out_of_tiles_only_successful_pieces_draw() {
        // A 64-voxel chunk spans 2x2x2 tiles: tiles [0,0,0] and [1,0,0] live
        // in the same chunk. Construct the exact case where a failed piece
        // reaches into the other tile, which a successful piece owns. Whole-
        // chunk filtering would block that tile too; `blocks_in` masks voxels.
        let terrain = Terrain::test_ground(1, 64);
        let piece = |home: Vec<[i64; 3]>, tiles: Vec<[i64; 3]>| MeshPiece {
            material: 2,
            center: [0.0; 3],
            size: [1.0; 3],
            triangles: 1,
            gltf: Vec::new(),
            texture: None,
            home_tiles: home,
            tiles,
        };
        let failed = vec![(0, piece(vec![[0, 0, 0]], vec![[0, 0, 0], [1, 0, 0]]))];
        let ok = piece(vec![[1, 0, 0]], vec![[1, 0, 0]]);
        let ok_home: HashSet<[i64; 3]> = ok.home_tiles.iter().copied().collect();
        let tiles = fallback_tiles(&failed, &ok_home);
        assert_eq!(tiles, vec![[0, 0, 0]], "the successful piece's tile must be excluded");

        let blocks = terrain.blocks_in(&tiles);
        assert!(!blocks.is_empty(), "test should produce fallback blocks");
        // Tile 0 is voxels 0..32, i.e. studs 0..128. A chunk-wide fallback
        // would reach 256 studs and cover the excluded tile as well.
        assert!(
            blocks.iter().all(|b| {
                let p = b[2].as_array().unwrap();
                let s = b[3].as_array().unwrap();
                p[0].as_f64().unwrap() + s[0].as_f64().unwrap() / 2.0 <= 128.0 + 0.001
            }),
            "fallback blocks spill into tile [1,0,0]"
        );
    }

    #[test]
    fn merged_gltf_aligns_buffers_and_keeps_indices_local() {
        let mut first: Value = serde_json::from_slice(&doubled_gltf(1)).unwrap();
        let mut data = embedded_buffer(&first);
        data.extend([0u8, 0]);
        first["buffers"][0]["byteLength"] = json!(data.len());
        first["buffers"][0]["uri"] = json!(format!(
            "data:application/octet-stream;base64,{}",
            BASE64.encode(&data)
        ));
        let first_len = data.len();
        let inputs = vec![
            ("1".into(), serde_json::to_vec(&first).unwrap()),
            ("2".into(), doubled_gltf(2)),
        ];
        let merged = merge_model_gltfs(&inputs).unwrap();
        let doc: Value = serde_json::from_slice(&merged).unwrap();
        assert_eq!(doc["nodes"][0]["name"], "Batch");
        assert_eq!(doc["nodes"][1]["name"], "1");
        assert_eq!(doc["nodes"][2]["name"], "2");
        assert_eq!(doc["meshes"][0]["name"], "scprp_mesh_000");
        assert_eq!(doc["meshes"][1]["name"], "scprp_mesh_001");
        assert_eq!(doc["bufferViews"].as_array().unwrap().len(), 8);
        assert_eq!(doc["accessors"].as_array().unwrap().len(), 8);
        for view in doc["bufferViews"].as_array().unwrap() {
            assert_eq!(view["buffer"], 0);
            assert_eq!(view["byteOffset"].as_u64().unwrap() % 4, 0);
        }
        for (index, accessor) in doc["accessors"].as_array().unwrap().iter().enumerate() {
            assert_eq!(accessor["bufferView"], index);
        }

        let second_base = (first_len + 3) & !3;
        assert_eq!(doc["bufferViews"][4]["byteOffset"], second_base);
        let combined = embedded_buffer(&doc);
        let indices = &doc["accessors"][7];
        let view = &doc["bufferViews"][indices["bufferView"].as_u64().unwrap() as usize];
        let start = view["byteOffset"].as_u64().unwrap() as usize
            + indices["byteOffset"].as_u64().unwrap_or(0) as usize;
        let values: Vec<u32> = combined[start..start + 24]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|chunk| u32::from_le_bytes(*chunk))
            .collect();
        let original: Value = serde_json::from_slice(&doubled_gltf(2)).unwrap();
        let original_indices = &original["accessors"][3];
        let original_view = &original["bufferViews"][3];
        let original_start = original_view["byteOffset"].as_u64().unwrap() as usize
            + original_indices["byteOffset"].as_u64().unwrap_or(0) as usize;
        let original_data = embedded_buffer(&original);
        let expected: Vec<u32> = original_data[original_start..original_start + 24]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|chunk| u32::from_le_bytes(*chunk))
            .collect();
        assert_eq!(values, expected);
        assert!(values.iter().all(|index| *index < 6));
    }

    #[test]
    fn unsupported_gltf_shapes_are_rejected() {
        for case in [
            "external",
            "sparse",
            "material",
            "morph",
            "skin",
            "animation",
            "camera",
            "extension",
        ] {
            let mut doc: Value = serde_json::from_slice(&doubled_gltf(1)).unwrap();
            match case {
                "external" => doc["buffers"][0]["uri"] = json!("mesh.bin"),
                "sparse" => doc["accessors"][0]["sparse"] = json!({"count": 0}),
                "material" => {
                    doc["materials"] = json!([]);
                    doc["meshes"][0]["primitives"][0]["material"] = json!(0);
                }
                "morph" => doc["meshes"][0]["primitives"][0]["targets"] = json!([]),
                "skin" => doc["skins"] = json!([]),
                "animation" => doc["animations"] = json!([]),
                "camera" => doc["cameras"] = json!([]),
                "extension" => doc["extensions"] = json!({}),
                _ => unreachable!(),
            }
            assert!(
                merge_model_gltfs(&[("1".into(), serde_json::to_vec(&doc).unwrap())]).is_err(),
                "accepted {case}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn one_model_uploads_and_maps_multiple_meshparts() {
        let mock = serve(100).await;
        let dir = std::env::temp_dir().join(format!("scprp-model-batch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let base = mock.base.lock().unwrap().clone();
        let uploader = Uploader::connect_to(&config(dir.clone()), "key", &base)
            .await
            .unwrap();
        let inputs = mesh_inputs(3);
        let first = uploader.model_meshes(inputs.clone()).await.unwrap();
        assert_eq!(first.len(), 3);
        assert_eq!(
            first
                .iter()
                .map(|(label, _)| label.as_str())
                .collect::<Vec<_>>(),
            ["1", "2", "3"]
        );
        assert!(first.iter().all(|(_, id)| !id.is_empty()));
        assert_eq!(mock.created(), 1);
        assert_eq!(mock.create_attempts(), 1);
        assert_eq!(mock.model_downloads(), 1);
        assert_eq!(uploader.uploaded.load(Ordering::Relaxed), 1);

        let caches = std::fs::read_dir(dir.join("terrain_assets/user-1"))
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".meshes.json")
            })
            .collect::<Vec<_>>();
        assert_eq!(caches.len(), 1);
        let cache: Value =
            serde_json::from_slice(&std::fs::read(caches[0].path()).unwrap()).unwrap();
        assert_eq!(cache["version"], MODEL_CACHE_VERSION);
        assert_eq!(cache["meshes"].as_object().unwrap().len(), 3);

        let second = uploader.model_meshes(inputs).await.unwrap();
        assert_eq!(second, first);
        assert_eq!(mock.created(), 1);
        assert_eq!(mock.model_downloads(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn model_id_is_saved_before_a_failed_download_is_retried() {
        let mock = serve(100).await;
        let dir = std::env::temp_dir().join(format!("scprp-model-retry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let base = mock.base.lock().unwrap().clone();
        let uploader = Uploader::connect_to(&config(dir.clone()), "key", &base)
            .await
            .unwrap();
        mock.fail_next_model_file();
        assert!(uploader.model_meshes(mesh_inputs(2)).await.is_err());
        assert_eq!(mock.created(), 1);
        assert_eq!(mock.model_downloads(), 1);
        assert_eq!(
            uploader.model_meshes(mesh_inputs(2)).await.unwrap().len(),
            2
        );
        assert_eq!(mock.created(), 1);
        assert_eq!(mock.model_downloads(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn invalid_and_oversize_batches_make_no_asset_request() {
        let mock = serve(100).await;
        let dir = std::env::temp_dir().join(format!("scprp-model-invalid-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let base = mock.base.lock().unwrap().clone();
        let uploader = Uploader::connect_to(&config(dir.clone()), "key", &base)
            .await
            .unwrap();
        let mut external: Value = serde_json::from_slice(&doubled_gltf(1)).unwrap();
        external["buffers"][0]["uri"] = json!("mesh.bin");
        assert!(uploader
            .model_meshes(vec![("1".into(), serde_json::to_vec(&external).unwrap())])
            .await
            .is_err());

        let mut huge: Value = serde_json::from_slice(&doubled_gltf(1)).unwrap();
        let data = vec![0u8; 13 * 1024 * 1024];
        huge["buffers"][0]["byteLength"] = json!(data.len());
        huge["buffers"][0]["uri"] = json!(format!(
            "data:application/octet-stream;base64,{}",
            BASE64.encode(&data)
        ));
        assert!(uploader
            .model_meshes(vec![("1".into(), serde_json::to_vec(&huge).unwrap())])
            .await
            .is_err());
        assert_eq!(mock.create_attempts(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn current_and_legacy_mesh_properties_share_id_extraction() {
        let mut node = rbx_map::Node::new(0, "MeshPart".into());
        node.props
            .insert("MeshContent", rbx_map::Value::Str("rbxassetid://41".into()));
        assert_eq!(node_mesh_id(&node).as_deref(), Some("41"));
        node.props
            .insert("MeshID", rbx_map::Value::Str("rbxassetid://42".into()));
        assert_eq!(node_mesh_id(&node).as_deref(), Some("42"));
        node.props
            .insert("MeshId", rbx_map::Value::Str("rbxassetid://43".into()));
        assert_eq!(node_mesh_id(&node).as_deref(), Some("43"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn configured_group_owns_generic_assets_without_user_introspection() {
        let mock = serve(20).await;
        let dir = std::env::temp_dir().join(format!(
            "scprp-terrain-group-{}-{}",
            std::process::id(),
            mock.next.load(Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let base = mock.base.lock().unwrap().clone();
        let mut cfg = config(dir.clone());
        cfg.roblox_creator_group_id = Some(123456789);
        let uploader = Uploader::connect_to(&cfg, "key", &base).await.unwrap();

        assert_eq!(mock.introspections.load(Ordering::Relaxed), 0);
        assert!(uploader.cache.ends_with("terrain_assets/group-123456789"));
        for kind in ["Model", "Image"] {
            let request = uploader.asset_request(kind);
            assert_eq!(request["assetType"], kind);
            assert_eq!(request["displayName"], kind);
            assert_eq!(request["description"], "");
            assert_eq!(
                request["creationContext"]["creator"]["groupId"],
                "123456789"
            );
            assert!(request["creationContext"]["creator"]
                .get("userId")
                .is_none());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn default_creator_is_namespaced_by_user_id() {
        let mock = serve(20).await;
        let dir = std::env::temp_dir().join(format!("scprp-terrain-user-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let base = mock.base.lock().unwrap().clone();
        let uploader = Uploader::connect_to(&config(dir.clone()), "key", &base)
            .await
            .unwrap();

        assert_eq!(mock.introspections.load(Ordering::Relaxed), 1);
        assert!(uploader.cache.ends_with("terrain_assets/user-1"));
        let request = uploader.asset_request("Model");
        assert_eq!(request["creationContext"]["creator"]["userId"], "1");
        assert!(request["creationContext"]["creator"]
            .get("groupId")
            .is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn upload_errors_do_not_persist_roblox_response_bodies() {
        let mock = serve(20).await;
        let dir = std::env::temp_dir().join(format!("scprp-terrain-error-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let base = mock.base.lock().unwrap().clone();
        let uploader = Uploader::connect_to(&config(dir.clone()), "key", &base)
            .await
            .unwrap();
        let secret = "signed-url-that-must-not-be-persisted";
        *mock.failure_body.lock().unwrap() = Some(format!(r#"{{"error":"{secret}"}}"#));
        let error = uploader.image(b"image").await.unwrap_err();
        assert!(error.contains("HTTP 400"), "{error}");
        assert!(!error.contains(secret), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn terrain_pieces_and_their_textures_all_upload() {
        // Ground over 5 x 5 chunks: several painted pieces (a texture each)
        // and tiled edges (a texture per material).
        let side = 32usize;
        let mock = serve(20).await;
        let dir = std::env::temp_dir().join(format!("scprp-terrain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let base = mock.base.lock().unwrap().clone();
        let uploader = Arc::new(
            Uploader::connect_to(&config(dir.clone()), "key", &base)
                .await
                .unwrap(),
        );
        let terrain = rbx_map::terrain::Terrain::test_ground(5, side);
        let (pieces, colliders) =
            terrain.shapes(Pieces::Wide, Default::default(), Textures::Painted);
        let painted = pieces.iter().filter(|p| p.texture.is_some()).count();
        let tiled: BTreeSet<u8> = pieces
            .iter()
            .filter(|p| p.texture.is_none())
            .map(|p| p.material)
            .collect();
        assert!(
            painted > 1 && !tiled.is_empty(),
            "{painted} painted, {tiled:?} tiled"
        );
        let total = pieces.len();
        let batches = expected_model_uploads(&pieces);
        let done = upload(
            uploader.clone(),
            &terrain,
            pieces,
            colliders,
            Textures::Painted,
            &Progress::default(),
        )
        .await
        .unwrap();
        assert_eq!((done.rows.len(), done.failed), (total, 0));
        // Painted pieces keep one mesh and one image each; the unpainted
        // pieces share a Model per batch, with one tiling texture per material.
        assert_eq!(
            uploader.uploaded.load(Ordering::Relaxed),
            painted * 2 + batches + tiled.len()
        );
        // Each row shows its piece's mesh and a texture.
        for row in &done.rows {
            let mesh = &row[11];
            assert!(
                mesh[2].as_str().unwrap().starts_with("rbxassetid://")
                    && mesh[3].as_str().unwrap().starts_with("rbxassetid://"),
                "{row}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn with_roblox_textures_only_meshes_upload() {
        let mock = serve(20).await;
        let dir =
            std::env::temp_dir().join(format!("scprp-roblox-textures-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let base = mock.base.lock().unwrap().clone();
        let uploader = Arc::new(
            Uploader::connect_to(&config(dir.clone()), "key", &base)
                .await
                .unwrap(),
        );
        let terrain = rbx_map::terrain::Terrain::test_ground(5, 32);
        let (pieces, colliders) =
            terrain.shapes(Pieces::Wide, Default::default(), Textures::Roblox);
        // Nothing painted: every piece is one material.
        assert!(pieces.iter().all(|p| p.texture.is_none()));
        let total = pieces.len();
        let batches = expected_model_uploads(&pieces);
        let done = upload(
            uploader.clone(),
            &terrain,
            pieces,
            colliders,
            Textures::Roblox,
            &Progress::default(),
        )
        .await
        .unwrap();
        assert_eq!((done.rows.len(), done.failed), (total, 0));
        // Only the meshes were uploaded, one Model per batch; each row shows
        // Roblox's texture of its material, tinted the map's colour of it.
        assert_eq!(uploader.uploaded.load(Ordering::Relaxed), batches);
        for row in &done.rows {
            let mesh = &row[11];
            let material = rbx_map::terrain::MATERIALS
                .iter()
                .position(|m| row[0] == *m)
                .unwrap() as u8;
            let (texture, tint) = terrain.roblox_texture(material).unwrap();
            assert_eq!(mesh[3], format!("rbxassetid://{texture}"), "{row}");
            assert_eq!(mesh[6], serde_json::json!(tint), "{row}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn rate_limited_creates_are_not_reposted() {
        // 10 uploads a second against 60 assets: the first burst hits the
        // limit. A 429 is a dispatched POST, so it must not be sent again.
        let mock = serve(10).await;
        let dir = std::env::temp_dir().join(format!("scprp-pace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let base = mock.base.lock().unwrap().clone();
        let uploader = Arc::new(
            Uploader::connect_to(&config(dir.clone()), "key", &base)
                .await
                .unwrap(),
        );
        let mut tasks = tokio::task::JoinSet::new();
        for n in 0..60u32 {
            let uploader = uploader.clone();
            tasks.spawn(async move {
                let bytes = format!("asset {n}").into_bytes();
                if n % 3 == 0 {
                    uploader.model_mesh(&bytes).await
                } else {
                    uploader.image(&bytes).await
                }
            });
        }
        let mut ok = 0;
        let mut rejected = 0;
        while let Some(done) = tasks.join_next().await {
            match done.unwrap() {
                Ok(_) => ok += 1,
                Err(e) => {
                    assert!(e.contains("429"), "{e}");
                    rejected += 1;
                }
            }
        }
        assert_eq!(mock.create_attempts(), 60, "one POST per asset");
        assert!(mock.rate_limited() > 0, "the mock must rate-limit a burst");
        assert!(rejected > 0 && ok > 0, "{ok} ok, {rejected} rejected");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_terrain_batch_maps_every_piece_to_its_mesh_id() {
        let mock = serve(100).await;
        let dir =
            std::env::temp_dir().join(format!("scprp-terrain-batch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let base = mock.base.lock().unwrap().clone();
        let uploader = Arc::new(
            Uploader::connect_to(&config(dir.clone()), "key", &base)
                .await
                .unwrap(),
        );
        let terrain = rbx_map::terrain::Terrain::test_ground(10, 32);
        let (pieces, colliders) =
            terrain.shapes(Pieces::Small, Default::default(), Textures::Roblox);
        let total = pieces.len();
        let models = expected_model_uploads(&pieces);
        assert!(models >= 1 && total > models, "{total} pieces, {models} models");
        let started = Instant::now();
        let done = upload(
            uploader.clone(),
            &terrain,
            pieces.clone(),
            colliders.clone(),
            Textures::Roblox,
            &Progress::default(),
        )
        .await
        .unwrap();
        assert_eq!((done.rows.len(), done.failed), (total, 0));
        assert_eq!(done.colliders, colliders);
        assert_eq!(mock.created(), models);
        assert_eq!(mock.model_downloads(), models);
        assert_eq!(uploader.uploaded.load(Ordering::Relaxed), models);

        // Every node in every Model is named for the piece it came from; the
        // mock gives one mesh id per node in that order.
        let mut expected: HashMap<usize, String> = HashMap::new();
        for model in 0..models {
            let id = (1000 + model).to_string();
            let gltf = mock.gltf(&id).expect("the batch glTF");
            for (position, (label, _)) in model_mesh_names(&gltf).into_iter().enumerate() {
                let n: usize = label.parse().unwrap();
                let mesh = format!("rbxassetid://{}", (1000 + model) * 1000 + position + 1);
                assert!(expected.insert(n, mesh).is_none(), "piece {n} twice");
            }
        }
        assert_eq!(expected.len(), total);
        for (n, got) in done.rows.iter().enumerate() {
            let mesh = &expected[&n];
            assert_eq!(got[11][2], *mesh, "piece {n}");
            assert_eq!(
                *got,
                row(&terrain, &pieces[n], mesh.trim_start_matches("rbxassetid://")),
                "piece {n}"
            );
        }

        // The same map on the same cache makes no further asset requests.
        let again = Arc::new(
            Uploader::connect_to(&config(dir.clone()), "key", &base)
                .await
                .unwrap(),
        );
        let second = upload(
            again,
            &terrain,
            pieces,
            colliders,
            Textures::Roblox,
            &Progress::default(),
        )
        .await
        .unwrap();
        assert_eq!(second.rows, done.rows);
        assert_eq!(mock.created(), models);
        assert_eq!(mock.model_downloads(), models);
        println!("{total} pieces in {models} models, mapped and cached in {:?}", started.elapsed());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_dispatched_batch_failure_is_not_reposted_as_singletons() {
        let mock = serve(100).await;
        let dir =
            std::env::temp_dir().join(format!("scprp-terrain-fallback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let base = mock.base.lock().unwrap().clone();
        let uploader = Arc::new(
            Uploader::connect_to(&config(dir.clone()), "key", &base)
                .await
                .unwrap(),
        );
        // One batch only: a 400 is a dispatched POST, not a preflight refusal.
        let terrain = rbx_map::terrain::Terrain::test_ground(5, 32);
        let (pieces, colliders) =
            terrain.shapes(Pieces::Small, Default::default(), Textures::Roblox);
        assert_eq!(expected_model_uploads(&pieces), 1);
        let secret = "signed-url-that-must-not-be-persisted";
        mock.fail_next_create_with_body(secret);
        let err = upload(
            uploader.clone(),
            &terrain,
            pieces.clone(),
            colliders,
            Textures::Roblox,
            &Progress::default(),
        )
        .await
        .err()
        .expect("all pieces failed, so upload returns an error");
        assert!(err.contains("HTTP 400"), "{err}");
        assert_eq!(mock.failed_creates(), 1);
        assert_eq!(mock.create_attempts(), 1, "no singleton or second pass");
        assert_eq!(mock.created(), 0);
        assert_eq!(uploader.uploads(), 0);
        for piece in &pieces {
            let path = dir
                .join("terrain_assets/user-1")
                .join(format!("{}.id", content_key(&piece.gltf)));
            assert!(!path.exists(), "no singleton was uploaded");
        }
        assert!(!err.contains(secret));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_cached_terrain_piece_is_not_put_in_a_new_batch() {
        let mock = serve(100).await;
        let dir =
            std::env::temp_dir().join(format!("scprp-terrain-cached-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let base = mock.base.lock().unwrap().clone();
        let uploader = Arc::new(
            Uploader::connect_to(&config(dir.clone()), "key", &base)
                .await
                .unwrap(),
        );
        let terrain = rbx_map::terrain::Terrain::test_ground(10, 32);
        let (pieces, colliders) =
            terrain.shapes(Pieces::Small, Default::default(), Textures::Roblox);
        let cached = "4242";
        uploader.remember_mesh(&pieces[0].gltf, cached).await;
        let done = upload(
            uploader.clone(),
            &terrain,
            pieces.clone(),
            colliders,
            Textures::Roblox,
            &Progress::default(),
        )
        .await
        .unwrap();
        let batches = expected_model_uploads(&pieces[1..]);
        assert_eq!(done.rows[0][11][2], format!("rbxassetid://{cached}"));
        assert_eq!(done.failed, 0);
        assert_eq!(mock.created(), batches);
        assert_eq!(uploader.uploaded.load(Ordering::Relaxed), batches);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_shared_cache_entry_is_never_overwritten_by_another_job() {
        let dir = std::env::temp_dir().join(format!(
            "scprp-terrain-shared-cache-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut shared = config(dir.join("shared"));
        shared.roblox_creator_group_id = Some(456);
        let uploader = Uploader::connect_to(&shared, "key", "http://127.0.0.1:1")
            .await
            .unwrap();
        assert!(uploader.cache.ends_with("terrain_assets/group-456"));
        assert!(uploader.cache.starts_with(dir.join("shared").join("terrain_assets")));

        uploader.remember_id("abc123", "1000").await;
        assert_eq!(uploader.remembered_id("abc123").await.as_deref(), Some("1000"));
        // A different session uploading identical bytes must reuse, not
        // replace, the id already installed under this content key.
        uploader.remember_id("abc123", "2000").await;
        assert_eq!(uploader.remembered_id("abc123").await.as_deref(), Some("1000"));
        // A truncated or foreign entry is rejected and can be repaired.
        std::fs::write(uploader.cache.join("abc123.id"), b"garbage").unwrap();
        assert!(uploader.remembered_id("abc123").await.is_none());
        uploader.remember_id("abc123", "3000").await;
        assert_eq!(uploader.remembered_id("abc123").await.as_deref(), Some("3000"));
        // Cache keys cannot escape the creator namespace.
        assert!(uploader.cache_path("../outside", "id").is_none());
        assert!(uploader.cache_path("a/b", "id").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A fake key used only against loopback listeners in the redirect tests.
    const TEST_KEY: &str = "loopback-test-key";

    /// What reached the second loopback server in the redirect tests.
    #[derive(Default)]
    struct SinkState {
        hits: AtomicUsize,
        key_header: AtomicUsize,
        key_body: AtomicUsize,
        finals: AtomicUsize,
    }

    #[derive(Clone)]
    struct OriginState {
        sink: String,
        origin: String,
    }

    /// Two loopback servers, on different ports so reqwest treats a hop as
    /// cross-host. The origin 307s the keyed metadata GET and introspect POST
    /// to the sink, and hands out a signed URL that 302s to the sink. The sink
    /// records whether the key followed, without ever needing a real key.
    async fn serve_redirects() -> (String, Arc<SinkState>) {
        let sink_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let sink_base = format!("http://{}", sink_listener.local_addr().unwrap());
        let origin_base = format!("http://{}", origin_listener.local_addr().unwrap());
        let sink = Arc::new(SinkState::default());

        let sink_app = axum::Router::new()
            .route("/record", get(record).post(record))
            .route("/final/:id", get(final_bytes))
            .with_state(sink.clone());
        tokio::spawn(async move { axum::serve(sink_listener, sink_app).await.unwrap() });

        let state = OriginState {
            sink: sink_base,
            origin: origin_base.clone(),
        };
        let origin_app = axum::Router::new()
            .route(&format!("{DELIVERY_PATH}/:id"), get(redirect_delivery))
            .route(INTROSPECT, post(redirect_to_record))
            .route(UPLOADS, post(redirect_to_record))
            .route("/signed/:id", get(signed))
            .with_state(state);
        tokio::spawn(async move { axum::serve(origin_listener, origin_app).await.unwrap() });
        (origin_base, sink)
    }

    async fn record(State(sink): State<Arc<SinkState>>, headers: HeaderMap, body: Bytes) -> Code {
        sink.hits.fetch_add(1, Ordering::SeqCst);
        if headers.contains_key("x-api-key") {
            sink.key_header.fetch_add(1, Ordering::SeqCst);
        }
        if body
            .windows(TEST_KEY.len())
            .any(|w| w == TEST_KEY.as_bytes())
        {
            sink.key_body.fetch_add(1, Ordering::SeqCst);
        }
        Code::OK
    }

    async fn final_bytes(State(sink): State<Arc<SinkState>>, headers: HeaderMap) -> Vec<u8> {
        sink.finals.fetch_add(1, Ordering::SeqCst);
        if headers.contains_key("x-api-key") {
            sink.key_header.fetch_add(1, Ordering::SeqCst);
        }
        b"<roblox version=\"4\" />".to_vec()
    }

    async fn redirect_to_record(State(state): State<OriginState>) -> axum::response::Response {
        let mut headers = HeaderMap::new();
        headers.insert(
            "location",
            format!("{}/record", state.sink).parse().unwrap(),
        );
        (Code::TEMPORARY_REDIRECT, headers).into_response()
    }

    async fn redirect_delivery(
        State(state): State<OriginState>,
        Path(id): Path<String>,
    ) -> axum::response::Response {
        if id == "8" {
            json!({ "location": format!("{}/signed/{id}", state.origin) })
                .to_string()
                .into_response()
        } else {
            let mut headers = HeaderMap::new();
            headers.insert(
                "location",
                format!("{}/record", state.sink).parse().unwrap(),
            );
            (Code::TEMPORARY_REDIRECT, headers).into_response()
        }
    }

    async fn signed(State(state): State<OriginState>, Path(id): Path<String>) -> impl IntoResponse {
        let mut headers = HeaderMap::new();
        headers.insert(
            "location",
            format!("{}/final/{id}", state.sink).parse().unwrap(),
        );
        (Code::FOUND, headers)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn keyed_metadata_does_not_follow_redirects() {
        let (origin, sink) = serve_redirects().await;
        let dir = std::env::temp_dir().join(format!("scprp-redirect-meta-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut cfg = config(dir.clone());
        cfg.roblox_creator_group_id = Some(1); // no introspection on connect
        let uploader = Uploader::connect_to(&cfg, TEST_KEY, &origin).await.unwrap();
        let err = uploader.download("7").await.unwrap_err();
        assert!(err.contains("HTTP 307"), "{err}");
        assert_eq!(
            sink.hits.load(Ordering::SeqCst),
            0,
            "a 3xx must not be followed with the key"
        );
        assert_eq!(sink.key_header.load(Ordering::SeqCst), 0);
        assert_eq!(sink.key_body.load(Ordering::SeqCst), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn key_in_introspect_body_is_not_replayed_on_redirect() {
        let (origin, sink) = serve_redirects().await;
        let dir = std::env::temp_dir().join(format!("scprp-redirect-body-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // No group id: connect() asks the key's owner via a POST with the key
        // in its body, which a 307 would otherwise replay to another host.
        let err = Uploader::connect_to(&config(dir.clone()), TEST_KEY, &origin)
            .await
            .err()
            .expect("connect must fail on a 307");
        assert!(err.contains("HTTP 307"), "{err}");
        assert_eq!(sink.hits.load(Ordering::SeqCst), 0);
        assert_eq!(sink.key_body.load(Ordering::SeqCst), 0);
        assert_eq!(sink.key_header.load(Ordering::SeqCst), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn signed_download_still_follows_redirects() {
        let (origin, _sink) = serve_redirects().await;
        let dir = std::env::temp_dir().join(format!("scprp-redirect-cdn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut cfg = config(dir.clone());
        cfg.roblox_creator_group_id = Some(1);
        let uploader = Uploader::connect_to(&cfg, TEST_KEY, &origin).await.unwrap();
        // A redirecting signed location is now refused rather than followed:
        // following it would let a delivery response point the bot anywhere.
        let err = uploader
            .download("8")
            .await
            .expect_err("a redirecting signed location is refused");
        let _ = err;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn keyed_multipart_upload_does_not_follow_redirects() {
        // The create POST carries x-api-key in a header and the key only in
        // its body via introspect; neither may reach a redirect target.
        let (origin, sink) = serve_redirects().await;
        let dir =
            std::env::temp_dir().join(format!("scprp-redirect-upload-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut cfg = config(dir.clone());
        cfg.roblox_creator_group_id = Some(1); // skip introspect on connect
        let uploader = Uploader::connect_to(&cfg, TEST_KEY, &origin).await.unwrap();
        let err = uploader
            .upload("Model", b"gltf", "mesh.gltf", "model/gltf+json")
            .await
            .expect_err("a 307 is not followed");
        assert!(err.message.contains("307"), "{err:?}");
        assert_eq!(sink.hits.load(Ordering::SeqCst), 0, "redirect was followed");
        assert_eq!(
            sink.key_header.load(Ordering::SeqCst),
            0,
            "x-api-key leaked"
        );
        assert_eq!(
            sink.key_body.load(Ordering::SeqCst),
            0,
            "key in body leaked"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_5xx_batch_failure_never_reposts() {
        let mock = serve(100).await;
        let dir = std::env::temp_dir().join(format!("scprp-5xx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let base = mock.base.lock().unwrap().clone();
        let uploader = Arc::new(
            Uploader::connect_to(&config(dir.clone()), "key", &base)
                .await
                .unwrap(),
        );
        let terrain = rbx_map::terrain::Terrain::test_ground(5, 32);
        let (pieces, colliders) =
            terrain.shapes(Pieces::Small, Default::default(), Textures::Roblox);
        assert_eq!(expected_model_uploads(&pieces), 1);
        mock.fail_next_create_with_status(500);
        let err = upload(
            uploader,
            &terrain,
            pieces,
            colliders,
            Textures::Roblox,
            &Progress::default(),
        )
        .await
        .err()
        .expect("all pieces failed, so upload returns an error");
        assert!(err.contains("HTTP 500"), "{err}");
        assert_eq!(mock.create_attempts(), 1, "no singleton or second pass");
        assert_eq!(mock.created(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_dropped_create_is_not_retried() {
        // A listener that accepts and hangs up without a reply models a POST
        // whose outcome is unknown; reqwest sees a dropped connection.
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = tcp.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let seen = hits.clone();
        let task = tokio::spawn(async move {
            while let Ok((_socket, _address)) = tcp.accept().await {
                seen.fetch_add(1, Ordering::SeqCst);
            }
        });
        let dir = std::env::temp_dir().join(format!("scprp-dropped-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut cfg = config(dir.clone());
        cfg.roblox_creator_group_id = Some(1);
        let uploader = Uploader::connect_to(&cfg, "fake-key", &format!("http://127.0.0.1:{port}"))
            .await
            .unwrap();
        let err = uploader
            .upload("Model", b"gltf", "mesh.gltf", "model/gltf+json")
            .await
            .expect_err("a dropped send must fail");
        assert_eq!(err.kind, CreateFailure::Dispatched);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "no retry after dropped send"
        );
        task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_moderated_asset_is_polled_not_created_again() {
        let mock = serve(100).await;
        let dir = std::env::temp_dir().join(format!("scprp-moderated-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let base = mock.base.lock().unwrap().clone();
        let uploader = Uploader::connect_to(&config(dir.clone()), "key", &base)
            .await
            .unwrap();
        mock.reject_moderation();
        let err = uploader
            .upload("Model", b"gltf", "mesh.gltf", "model/gltf+json")
            .await
            .expect_err("moderation rejected the asset");
        assert!(err.message.contains("moderation"), "{err:?}");
        assert_eq!(err.kind, CreateFailure::Dispatched);
        assert_eq!(mock.create_attempts(), 1);
        assert_eq!(mock.created(), 1, "the asset existed despite the error");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_preflight_batch_rejection_still_allows_singletons() {
        let mock = serve(100).await;
        let dir = std::env::temp_dir().join(format!("scprp-preflight-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let base = mock.base.lock().unwrap().clone();
        let uploader = Uploader::connect_to(&config(dir.clone()), "key", &base)
            .await
            .unwrap();
        let terrain = rbx_map::terrain::Terrain::test_ground(5, 32);
        let (pieces, _) = terrain.shapes(Pieces::Small, Default::default(), Textures::Roblox);
        let mut piece = pieces[0].clone();
        piece.gltf = b"not a glTF".to_vec(); // rejected locally, before a POST
        assert!(matches!(
            upload_batch(Arc::new(uploader), vec![(0, piece)]).await,
            WorkDone::Retry(_)
        ));
        assert_eq!(mock.create_attempts(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
