//! Runtime configuration, loaded from the environment (via a `.env` file in
//! development, or real env vars in production). A single `PUBLIC_BASE_URL`
//! covers both the local-cloudflared and the deployed-subdomain cases.

use crate::http::allow::{self, Cidr};
use std::fmt;
use std::path::PathBuf;

#[derive(Clone)]
pub struct Config {
    /// Discord bot token.
    pub discord_token: String,
    /// Public base URL the in-game addon will call, e.g.
    /// `https://maps.example.com` (no trailing slash). This is what gets baked
    /// into each generated addon script as `URL`.
    pub public_base_url: String,
    /// Address the HTTP server binds to locally, e.g. `0.0.0.0:8080`.
    pub http_bind: String,
    /// Most requests served at once for one map (`HTTP_MAX_INFLIGHT`,
    /// default 8; 0 disables the cap). A game server fetches pages one or two
    /// at a time, so this only stops a token being hammered.
    pub http_max_inflight: usize,
    /// Where uploaded maps and their records are stored.
    pub data_dir: PathBuf,
    /// Root of the persistent asset cache (`unions/` and `terrain_assets/`).
    /// It defaults to `data_dir` so existing caches keep working; the node
    /// points it at a directory outside the private per-job work dirs.
    pub asset_cache_dir: PathBuf,
    /// Caller IPs the HTTP API accepts (`ALLOWED_IPS`, default `roblox`).
    /// `None` (`ALLOWED_IPS=any`) accepts everyone.
    pub allowed_ips: Option<Vec<Cidr>>,
    /// Proxies whose client-IP header is believed (`TRUSTED_PROXIES`, default
    /// loopback, i.e. a local cloudflared).
    pub trusted_proxies: Vec<Cidr>,
    /// Header carrying the real caller IP from a trusted proxy
    /// (`CLIENT_IP_HEADER`, default `cf-connecting-ip`), lowercased.
    pub client_ip_header: String,
    /// Role whose members may use the slash commands (`HANDLER_ROLE_ID`).
    /// Used as the fallback when `HANDLER_ROLE_IDS` has no entry for a guild.
    pub handler_role_id: u64,
    /// Per-guild handler roles (`HANDLER_ROLE_IDS=guild:role,guild:role`).
    pub handler_roles: std::collections::HashMap<u64, u64>,
    /// Largest file `/upload-url` will download (`UPLOAD_MAX_MB`, default 100).
    pub upload_max_bytes: u64,
    /// Largest total size of stored maps (`STORAGE_MAX_MB`, default 8192;
    /// 0 disables the cap). A new map that would exceed it is rejected.
    pub storage_max_bytes: u64,
    /// Most maps kept at once (`MAX_MAPS`, default 0 = unlimited).
    pub max_maps: usize,
    /// Per-guild storage cap (`GUILD_STORAGE_MAX_MB`, default 2048; 0
    /// disables).
    pub guild_storage_max_bytes: u64,
    /// Per-guild map cap (`GUILD_MAX_MAPS`, default 50; 0 disables).
    pub guild_max_maps: usize,
    /// Per-user map cap (`USER_MAX_MAPS`, default 0 = unlimited; 0 disables).
    pub user_max_maps: usize,
    /// Uploads allowed to wait for the single conversion slot (`UPLOAD_QUEUE`,
    /// default 8; 0 means unlimited).
    pub upload_queue: usize,
    /// HTTP requests allowed per caller IP per minute (`RATE_LIMIT_PER_MIN`,
    /// default 120; 0 disables). Each IP gets a token bucket of this size.
    pub rate_limit_per_min: u32,
    /// Roblox Open Cloud key (`ROBLOX_API_KEY`) with the Legacy Asset
    /// permission, used to download unions' parts. Without it unions stay
    /// boxes.
    pub roblox_api_key: Option<String>,
    /// Optional private Worker endpoint for `/upload-url` downloads
    /// (`UPLOAD_PROXY_URL`). The target URL is fetched by Cloudflare so the
    /// bot's public IP is not disclosed to arbitrary link hosts.
    pub upload_proxy_url: Option<String>,
    /// Bearer token for the private upload-fetch Worker (`UPLOAD_PROXY_TOKEN`).
    pub upload_proxy_token: Option<String>,
    /// Optional Roblox group that owns newly uploaded assets
    /// (`ROBLOX_CREATOR_GROUP_ID`). When unset, assets belong to the API key's
    /// user. A dedicated automation group keeps the key owner's identity out
    /// of public asset pages.
    pub roblox_creator_group_id: Option<u64>,
    /// How detailed terrain colliders are (`TERRAIN_COLLIDERS`: `accurate`,
    /// the default, `high` for tighter plates on rough ground at the cost of
    /// parts, or `light`).
    pub terrain_colliders: rbx_map::terrain::Colliders,
    /// How terrain meshes are cut into pieces by default (`TERRAIN_PIECES`:
    /// `wide`, the default, or `small`); `/upload`'s `small-terrain` picks
    /// per map.
    pub terrain_pieces: rbx_map::terrain::Pieces,
    /// How terrain meshes are textured (`TERRAIN_TEXTURES`: `roblox`, the
    /// default, Roblox's own material textures, nothing uploaded; or
    /// `painted`, textures made and uploaded here, ground painted in the
    /// map's colours).
    pub terrain_textures: rbx_map::terrain::Textures,
    /// What big meshes and unions collide as (`MESH_COLLISION`: `shape`, the
    /// default, as the shape Roblox saved for them; or `box`, their whole
    /// box, which walls off doorways and what's inside them).
    pub mesh_collision: rbx_map::MeshCollision,
    /// How much lights from dark maps are brightened for SCP:RP's lighting
    /// (`LIGHT_BOOST`: 0 by default; see `rbx_map::lights::suit_lights`
    /// works out from the map's own; 0 never; 2 twice that; ...).
    pub light_boost: f64,
}

/// Configuration for the always-on headless node. It has no Discord identity,
/// no conversion settings and no upload quotas: maps arrive as ready-made
/// bundles, and both the setup code hash and the session HMAC key stay out of
/// `Debug` and out of every reply.
#[derive(Clone)]
pub struct NodeConfig {
    pub public_base_url: String,
    pub data_dir: PathBuf,
    /// Shared, persistent root for downloaded unions and uploaded terrain
    /// assets (`NODE_ASSET_CACHE_DIR`, default `DATA_DIR`). Never inside the
    /// private `.jobs` tree, which is deleted when a job ends.
    pub asset_cache_dir: PathBuf,
    pub http_bind: String,
    /// SHA-256 digest of the one-time setup code (never the code itself).
    pub admin_hash: [u8; 32],
    /// HMAC key for session tokens.
    pub token_secret: Vec<u8>,
    pub token_ttl_secs: u64,
    pub max_upload_bytes: u64,
    /// Most maps one session user may install (0 = unlimited).
    pub user_max_maps: usize,
    /// Most on-disk bytes one session user may install (0 = unlimited).
    pub user_max_bytes: u64,
    /// Newline-separated SHA-256 hashes of revoked token ids / prefixes.
    pub revoked_file: PathBuf,
    /// Private Roblox Open Cloud key used only by server-side `/v1/import`.
    /// Never printed, logged or sent to a client.
    pub roblox_api_key: String,
    /// Most conversions running at once; extra jobs wait in the queue.
    pub max_convert: usize,
    /// Waiting slots beyond the active converters (`NODE_QUEUE_MAX`).
    pub queue_max: usize,
    /// Wall-clock limit for one child conversion (`NODE_CONVERT_TIMEOUT_SECS`).
    pub convert_timeout_secs: u64,
    /// Address-space limit for one child conversion (`NODE_CHILD_MEMORY_MB`).
    pub child_memory_mb: u64,
    /// Running conversions one session may have (`NODE_USER_INFLIGHT`), plus
    /// at most one queued job.
    pub user_inflight: usize,
    /// How long a finished job stays readable (`NODE_JOB_TTL_SECS`).
    pub job_ttl_secs: u64,
    /// How long a done job keeps its result (`NODE_JOB_RESULT_TTL_SECS`).
    pub job_result_ttl_secs: u64,
    /// Global on-disk cap for the whole node (`NODE_STORAGE_MAX_MB`, default
    /// 4096). Checked before extraction/conversion and again after install.
    pub storage_max_bytes: u64,
    /// Global map count cap for the whole node (`NODE_MAX_MAPS`, default 1000).
    pub max_maps: usize,
    /// Distinct client ids one hashed IP may register per day
    /// (`NODE_MAX_IDS_PER_IP_PER_DAY`, default 50). Persisted in DATA_DIR.
    pub max_ids_per_ip_per_day: usize,
    /// All activations allowed per day, across every IP
    /// (`NODE_MAX_ACTIVATIONS_PER_DAY`, default 200). Independent of the
    /// short activation burst bucket.
    pub max_activations_per_day: usize,
    /// Where the daily identity counters are persisted (0600).
    pub identity_file: PathBuf,
    /// `None` accepts any IP; map routes still need a bearer map token and the
    /// administration routes need a signed session token.
    pub allowed_ips: Option<Vec<Cidr>>,
    pub trusted_proxies: Vec<Cidr>,
    pub client_ip_header: String,
}

impl fmt::Debug for NodeConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NodeConfig")
            .field("public_base_url", &self.public_base_url)
            .field("data_dir", &self.data_dir)
            .field("asset_cache_dir", &self.asset_cache_dir)
            .field("http_bind", &self.http_bind)
            .field("admin_hash", &"[redacted]")
            .field("token_secret", &"[redacted]")
            .field("token_ttl_secs", &self.token_ttl_secs)
            .field("max_upload_bytes", &self.max_upload_bytes)
            .field("user_max_maps", &self.user_max_maps)
            .field("user_max_bytes", &self.user_max_bytes)
            .field("revoked_file", &self.revoked_file)
            .field("roblox_api_key", &"[redacted]")
            .field("max_convert", &self.max_convert)
            .field("queue_max", &self.queue_max)
            .field("convert_timeout_secs", &self.convert_timeout_secs)
            .field("child_memory_mb", &self.child_memory_mb)
            .field("user_inflight", &self.user_inflight)
            .field("job_ttl_secs", &self.job_ttl_secs)
            .field("job_result_ttl_secs", &self.job_result_ttl_secs)
            .field("storage_max_bytes", &self.storage_max_bytes)
            .field("max_maps", &self.max_maps)
            .field("max_ids_per_ip_per_day", &self.max_ids_per_ip_per_day)
            .field("max_activations_per_day", &self.max_activations_per_day)
            .field("identity_file", &self.identity_file)
            .field("allowed_ips", &self.allowed_ips)
            .field("trusted_proxies", &self.trusted_proxies)
            .field("client_ip_header", &self.client_ip_header)
            .finish()
    }
}

impl NodeConfig {
    /// The subset of `Config` the shared storage/HTTP state needs. Node mode
    /// never converts maps, so no Roblox credentials or Discord-cap related
    /// settings are involved; the allowlist and body cap do carry over.
    pub fn app_config(&self) -> Config {
        let mut config = Config::local(
            self.data_dir.clone(),
            self.public_base_url.clone(),
            self.http_bind.clone(),
            None,
            None,
        );
        config.asset_cache_dir = self.asset_cache_dir.clone();
        config.allowed_ips = self.allowed_ips.clone();
        config.trusted_proxies = self.trusted_proxies.clone();
        config.client_ip_header = self.client_ip_header.clone();
        config.upload_max_bytes = self.max_upload_bytes;
        // The shared storage layer enforces the node's global caps too, so a
        // server-side conversion can't exceed them even when it runs through
        // the local-convert pipeline.
        config.storage_max_bytes = self.storage_max_bytes;
        config.max_maps = self.max_maps;
        config
    }

    /// Load the node configuration from the environment. Unlike
    /// [`Config::from_env`] this never asks for a Discord token or role ids.
    pub fn from_env() -> Result<Self, String> {
        let _ = dotenvy::dotenv();
        let mut public_base_url = require("PUBLIC_BASE_URL")?;
        while public_base_url.ends_with('/') {
            public_base_url.pop();
        }
        let data_dir = PathBuf::from(require("DATA_DIR")?);
        // Conversion children must write their asset caches here, never into
        // the private per-job work dir that is deleted after the job ends.
        let asset_cache_dir = std::env::var("NODE_ASSET_CACHE_DIR")
            .ok()
            .map(PathBuf::from)
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| data_dir.clone());
        let jobs_dir = data_dir.join(".jobs");
        if asset_cache_dir == jobs_dir || asset_cache_dir.starts_with(&jobs_dir) {
            return Err("NODE_ASSET_CACHE_DIR must be outside DATA_DIR/.jobs".to_string());
        }
        let http_bind = require("HTTP_BIND")?;
        let admin_hash = parse_hex_hash(&require("NODE_ADMIN_HASH")?)?;
        let token_secret = require("NODE_TOKEN_SECRET")?.into_bytes();
        if token_secret.len() < 32 {
            return Err("NODE_TOKEN_SECRET must be at least 32 characters".to_string());
        }
        let token_ttl_secs: u64 = optional("NODE_TOKEN_TTL_SECS", "86400")
            .trim()
            .parse()
            .map_err(|_| "NODE_TOKEN_TTL_SECS must be a positive whole number".to_string())?;
        if token_ttl_secs == 0 {
            return Err("NODE_TOKEN_TTL_SECS must be a positive whole number".to_string());
        }
        let upload_max_mb: u64 = optional("NODE_MAX_UPLOAD_MB", "100")
            .trim()
            .parse()
            .map_err(|_| "NODE_MAX_UPLOAD_MB must be a positive whole number".to_string())?;
        if upload_max_mb == 0 {
            return Err("NODE_MAX_UPLOAD_MB must be a positive whole number".to_string());
        }
        let max_upload_bytes = upload_max_mb
            .checked_mul(1024 * 1024)
            .ok_or_else(|| "NODE_MAX_UPLOAD_MB is too large".to_string())?;
        let user_max_maps: usize = optional("NODE_USER_MAX_MAPS", "5")
            .trim()
            .parse()
            .map_err(|_| "NODE_USER_MAX_MAPS must be a whole number (0 disables the cap)".to_string())?;
        let user_max_mb: u64 = optional("NODE_USER_MAX_MB", "256")
            .trim()
            .parse()
            .map_err(|_| "NODE_USER_MAX_MB must be a whole number (0 disables the cap)".to_string())?;
        let user_max_bytes = user_max_mb
            .checked_mul(1024 * 1024)
            .ok_or_else(|| "NODE_USER_MAX_MB is too large".to_string())?;
        let revoked_file = std::env::var("NODE_REVOKED_FILE")
            .ok()
            .map(PathBuf::from)
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| data_dir.join("node-revoked.txt"));
        // Required only in node mode, where conversions run on the VPS with
        // the operator's key. No Discord token or CLI flag is involved.
        let roblox_api_key = require("ROBLOX_API_KEY")?;
        let max_convert: usize = optional("NODE_MAX_CONVERT", "1")
            .trim()
            .parse()
            .ok()
            .filter(|n| *n > 0)
            .ok_or_else(|| "NODE_MAX_CONVERT must be a positive whole number".to_string())?;
        let queue_max: usize = optional("NODE_QUEUE_MAX", "4")
            .trim()
            .parse()
            .map_err(|_| "NODE_QUEUE_MAX must be a whole number (0 disables waiting)".to_string())?;
        let convert_timeout_secs: u64 = optional("NODE_CONVERT_TIMEOUT_SECS", "600")
            .trim()
            .parse()
            .ok()
            .filter(|n| *n > 0)
            .ok_or_else(|| "NODE_CONVERT_TIMEOUT_SECS must be a positive whole number".to_string())?;
        let child_memory_mb: u64 = optional("NODE_CHILD_MEMORY_MB", "2048")
            .trim()
            .parse()
            .ok()
            .filter(|n| *n > 0)
            .ok_or_else(|| "NODE_CHILD_MEMORY_MB must be a positive whole number".to_string())?;
        let user_inflight: usize = optional("NODE_USER_INFLIGHT", "1")
            .trim()
            .parse()
            .ok()
            .filter(|n| *n > 0)
            .ok_or_else(|| "NODE_USER_INFLIGHT must be a positive whole number".to_string())?;
        let job_ttl_secs: u64 = optional("NODE_JOB_TTL_SECS", "1800")
            .trim()
            .parse()
            .ok()
            .filter(|n| *n > 0)
            .ok_or_else(|| "NODE_JOB_TTL_SECS must be a positive whole number".to_string())?;
        let job_result_ttl_secs: u64 = optional("NODE_JOB_RESULT_TTL_SECS", "600")
            .trim()
            .parse()
            .ok()
            .filter(|n| *n > 0)
            .ok_or_else(|| "NODE_JOB_RESULT_TTL_SECS must be a positive whole number".to_string())?;
        let storage_max_mb: u64 = optional("NODE_STORAGE_MAX_MB", "4096")
            .trim()
            .parse()
            .map_err(|_| "NODE_STORAGE_MAX_MB must be a whole number (0 disables the cap)".to_string())?;
        let storage_max_bytes = storage_max_mb
            .checked_mul(1024 * 1024)
            .ok_or_else(|| "NODE_STORAGE_MAX_MB is too large".to_string())?;
        let max_maps: usize = optional("NODE_MAX_MAPS", "1000")
            .trim()
            .parse()
            .map_err(|_| "NODE_MAX_MAPS must be a whole number (0 disables the cap)".to_string())?;
        let max_ids_per_ip_per_day: usize = optional("NODE_MAX_IDS_PER_IP_PER_DAY", "50")
            .trim()
            .parse()
            .map_err(|_| "NODE_MAX_IDS_PER_IP_PER_DAY must be a whole number (0 disables the cap)".to_string())?;
        let max_activations_per_day: usize = optional("NODE_MAX_ACTIVATIONS_PER_DAY", "200")
            .trim()
            .parse()
            .map_err(|_| "NODE_MAX_ACTIVATIONS_PER_DAY must be a whole number (0 disables the cap)".to_string())?;
        let identity_file = std::env::var("NODE_IDENTITY_FILE")
            .ok()
            .map(PathBuf::from)
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| data_dir.join("node-identities.json"));
        let allowed = optional("ALLOWED_IPS", "any");
        let allowed_ips = if allowed.trim().eq_ignore_ascii_case("any") {
            None
        } else {
            Some(allow::parse_list(&allowed).map_err(|e| format!("ALLOWED_IPS: {e}"))?)
        };
        let trusted_proxies = allow::parse_list(&optional("TRUSTED_PROXIES", "127.0.0.0/8,::1"))
            .map_err(|e| format!("TRUSTED_PROXIES: {e}"))?;
        // Node mode is deployed behind Caddy, which does not strip
        // CF-Connecting-IP on its own: a caller could supply it directly and
        // get a fresh identity bucket for every request. Only the rightmost
        // X-Forwarded-For hop of a trusted proxy is accepted.
        let client_ip_header = optional("CLIENT_IP_HEADER", "x-forwarded-for")
            .trim()
            .to_ascii_lowercase();
        if client_ip_header != "x-forwarded-for" {
            return Err(
                "node mode requires CLIENT_IP_HEADER=x-forwarded-for (set by the trusted proxy)"
                    .to_string(),
            );
        }
        Ok(Self {
            public_base_url,
            data_dir,
            asset_cache_dir,
            http_bind,
            admin_hash,
            token_secret,
            token_ttl_secs,
            max_upload_bytes,
            user_max_maps,
            user_max_bytes,
            revoked_file,
            roblox_api_key,
            max_convert,
            queue_max,
            convert_timeout_secs,
            child_memory_mb,
            user_inflight,
            job_ttl_secs,
            job_result_ttl_secs,
            storage_max_bytes,
            max_maps,
            max_ids_per_ip_per_day,
            max_activations_per_day,
            identity_file,
            allowed_ips,
            trusted_proxies,
            client_ip_header,
        })
    }
}

fn parse_hex_hash(raw: &str) -> Result<[u8; 32], String> {
    let raw = raw.trim();
    if raw.len() != 64 {
        return Err("NODE_ADMIN_HASH must be 64 hex characters (sha256 of the setup code)".into());
    }
    let mut hash = [0u8; 32];
    let bytes = raw.as_bytes();
    for (index, slot) in hash.iter_mut().enumerate() {
        let hi = hex_nibble(bytes[index * 2]).ok_or_else(|| "NODE_ADMIN_HASH is not hex".to_string())?;
        let lo = hex_nibble(bytes[index * 2 + 1]).ok_or_else(|| "NODE_ADMIN_HASH is not hex".to_string())?;
        *slot = (hi << 4) | lo;
    }
    Ok(hash)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

impl fmt::Debug for Config {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Config")
            .field(
                "discord_token",
                &if self.discord_token.is_empty() {
                    "empty"
                } else {
                    "[redacted]"
                },
            )
            .field("public_base_url", &self.public_base_url)
            .field("http_bind", &self.http_bind)
            .field("http_max_inflight", &self.http_max_inflight)
            .field("data_dir", &self.data_dir)
            .field("asset_cache_dir", &self.asset_cache_dir)
            .field("allowed_ips", &self.allowed_ips)
            .field("trusted_proxies", &self.trusted_proxies)
            .field("client_ip_header", &self.client_ip_header)
            .field("handler_role_id", &self.handler_role_id)
            .field("handler_roles", &self.handler_roles)
            .field("upload_max_bytes", &self.upload_max_bytes)
            .field("storage_max_bytes", &self.storage_max_bytes)
            .field("max_maps", &self.max_maps)
            .field("guild_storage_max_bytes", &self.guild_storage_max_bytes)
            .field("guild_max_maps", &self.guild_max_maps)
            .field("user_max_maps", &self.user_max_maps)
            .field("upload_queue", &self.upload_queue)
            .field("rate_limit_per_min", &self.rate_limit_per_min)
            .field("roblox_api_key", &self.roblox_api_key.as_ref().map(|_| "[redacted]"))
            .field("upload_proxy_url", &self.upload_proxy_url)
            .field("upload_proxy_token", &self.upload_proxy_token.as_ref().map(|_| "[redacted]"))
            .field("roblox_creator_group_id", &self.roblox_creator_group_id)
            .field("terrain_colliders", &self.terrain_colliders)
            .field("terrain_pieces", &self.terrain_pieces)
            .field("terrain_textures", &self.terrain_textures)
            .field("mesh_collision", &self.mesh_collision)
            .field("light_boost", &self.light_boost)
            .finish()
    }
}

impl Config {
    /// Load the headless node configuration. Kept here so every mode is
    /// entered through a `Config::from_*` constructor; node mode has no
    /// Discord token, and returns [`NodeConfig`] rather than [`Config`].
    pub fn from_env_node() -> Result<NodeConfig, String> {
        NodeConfig::from_env()
    }

    /// Configuration for the headless local desktop workflow. It has no
    /// Discord identity, quotas or IP allowlist: the server binds to loopback,
    /// and every map is protected by its own bearer token.
    pub fn local(
        data_dir: PathBuf,
        public_base_url: String,
        http_bind: String,
        roblox_api_key: Option<String>,
        roblox_creator_group_id: Option<u64>,
    ) -> Self {
        let mut public_base_url = public_base_url;
        while public_base_url.ends_with('/') {
            public_base_url.pop();
        }
        Self {
            discord_token: String::new(),
            public_base_url,
            http_bind,
            http_max_inflight: 8,
            data_dir: data_dir.clone(),
            asset_cache_dir: data_dir,
            allowed_ips: None,
            trusted_proxies: allow::parse_list("127.0.0.0/8,::1").expect("loopback CIDRs"),
            client_ip_header: "cf-connecting-ip".into(),
            handler_role_id: 0,
            handler_roles: Default::default(),
            upload_max_bytes: 0,
            storage_max_bytes: 0,
            max_maps: 0,
            guild_storage_max_bytes: 0,
            guild_max_maps: 0,
            user_max_maps: 0,
            upload_queue: 1,
            rate_limit_per_min: 120,
            roblox_api_key,
            upload_proxy_url: None,
            upload_proxy_token: None,
            roblox_creator_group_id,
            terrain_colliders: Default::default(),
            terrain_pieces: Default::default(),
            terrain_textures: Default::default(),
            mesh_collision: Default::default(),
            light_boost: 0.0,
        }
    }

    /// Load configuration, returning a human-readable error if a required
    /// variable is missing.
    pub fn from_env() -> Result<Self, String> {
        // Load .env if present; ignore if it isn't.
        let _ = dotenvy::dotenv();

        let discord_token = require("DISCORD_TOKEN")?;
        let mut public_base_url = require("PUBLIC_BASE_URL")?;
        // Normalise: strip any trailing slash so `URL .. path` is well-formed.
        while public_base_url.ends_with('/') {
            public_base_url.pop();
        }
        let http_bind = std::env::var("HTTP_BIND").unwrap_or_else(|_| "0.0.0.0:8080".to_string());
        let http_max_inflight: usize = optional("HTTP_MAX_INFLIGHT", "8")
            .trim()
            .parse()
            .map_err(|_| "HTTP_MAX_INFLIGHT must be a whole number (0 disables the cap)".to_string())?;
        if http_max_inflight > 4096 {
            return Err("HTTP_MAX_INFLIGHT must be 4096 or less (0 disables the cap)".to_string());
        }
        let data_dir: PathBuf = std::env::var("DATA_DIR")
            .unwrap_or_else(|_| "./data".to_string())
            .into();
        let allowed = optional("ALLOWED_IPS", "roblox");
        let allowed_ips = if allowed.trim().eq_ignore_ascii_case("any") {
            None
        } else {
            Some(allow::parse_list(&allowed).map_err(|e| format!("ALLOWED_IPS: {e}"))?)
        };
        let trusted_proxies = allow::parse_list(&optional("TRUSTED_PROXIES", "127.0.0.0/8,::1"))
            .map_err(|e| format!("TRUSTED_PROXIES: {e}"))?;
        let client_ip_header = optional("CLIENT_IP_HEADER", "cf-connecting-ip")
            .trim()
            .to_ascii_lowercase();
        let handler_role_id = require("HANDLER_ROLE_ID")?
            .trim()
            .parse()
            .map_err(|_| "HANDLER_ROLE_ID must be a numeric Discord role id".to_string())?;
        let mut handler_roles = std::collections::HashMap::new();
        for item in optional("HANDLER_ROLE_IDS", "")
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
        {
            let (guild, role) = item
                .split_once(':')
                .ok_or_else(|| format!("HANDLER_ROLE_IDS item `{item}` must be guild:role"))?;
            let guild: u64 = guild
                .trim()
                .parse()
                .map_err(|_| format!("HANDLER_ROLE_IDS guild `{guild}` must be numeric"))?;
            let role: u64 = role
                .trim()
                .parse()
                .map_err(|_| format!("HANDLER_ROLE_IDS role `{role}` must be numeric"))?;
            handler_roles.insert(guild, role);
        }
        let upload_max_bytes = upload_max_bytes_from_env()?;
        let storage_max_mb: u64 = optional("STORAGE_MAX_MB", "8192")
            .trim()
            .parse()
            .map_err(|_| "STORAGE_MAX_MB must be a whole number (0 disables the cap)".to_string())?;
        let storage_max_bytes = storage_max_mb
            .checked_mul(1024 * 1024)
            .ok_or_else(|| "STORAGE_MAX_MB is too large".to_string())?;
        let max_maps: usize = optional("MAX_MAPS", "0")
            .trim()
            .parse()
            .map_err(|_| "MAX_MAPS must be a whole number (0 means unlimited)".to_string())?;
        let guild_storage_max_mb: u64 = optional("GUILD_STORAGE_MAX_MB", "2048")
            .trim()
            .parse()
            .map_err(|_| {
                "GUILD_STORAGE_MAX_MB must be a whole number (0 disables the cap)".to_string()
            })?;
        let guild_storage_max_bytes = guild_storage_max_mb
            .checked_mul(1024 * 1024)
            .ok_or_else(|| "GUILD_STORAGE_MAX_MB is too large".to_string())?;
        let guild_max_maps: usize = optional("GUILD_MAX_MAPS", "50")
            .trim()
            .parse()
            .map_err(|_| {
                "GUILD_MAX_MAPS must be a whole number (0 means unlimited)".to_string()
            })?;
        let user_max_maps: usize = optional("USER_MAX_MAPS", "0")
            .trim()
            .parse()
            .map_err(|_| {
                "USER_MAX_MAPS must be a whole number (0 means unlimited)".to_string()
            })?;
        let upload_queue: usize = optional("UPLOAD_QUEUE", "8")
            .trim()
            .parse()
            .map_err(|_| "UPLOAD_QUEUE must be a whole number (0 means unlimited)".to_string())?;
        let rate_limit_per_min: u32 = optional("RATE_LIMIT_PER_MIN", "120")
            .trim()
            .parse()
            .map_err(|_| "RATE_LIMIT_PER_MIN must be a whole number (0 disables it)".to_string())?;
        let roblox_api_key = std::env::var("ROBLOX_API_KEY")
            .ok()
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty());
        let roblox_creator_group_id = match optional("ROBLOX_CREATOR_GROUP_ID", "").trim() {
            "" => None,
            value => Some(
                value
                    .parse::<u64>()
                    .ok()
                    .filter(|id| *id > 0)
                    .ok_or_else(|| {
                        "ROBLOX_CREATOR_GROUP_ID must be a positive numeric Roblox group id"
                            .to_string()
                    })?,
            ),
        };
        let (upload_proxy_url, upload_proxy_token) = upload_proxy_from_env()?;

        let terrain_colliders = match optional("TERRAIN_COLLIDERS", "accurate").trim().to_ascii_lowercase().as_str() {
            "accurate" => rbx_map::terrain::Colliders::Accurate,
            "high" => rbx_map::terrain::Colliders::High,
            "light" => rbx_map::terrain::Colliders::Light,
            _ => return Err("TERRAIN_COLLIDERS must be `accurate`, `high` or `light`".to_string()),
        };
        let mesh_collision = match optional("MESH_COLLISION", "shape").trim().to_ascii_lowercase().as_str() {
            "shape" => rbx_map::MeshCollision::Shape,
            "box" => rbx_map::MeshCollision::Box,
            _ => return Err("MESH_COLLISION must be `shape` or `box`".to_string()),
        };
        let terrain_pieces = match optional("TERRAIN_PIECES", "wide").trim().to_ascii_lowercase().as_str() {
            "wide" => rbx_map::terrain::Pieces::Wide,
            "small" => rbx_map::terrain::Pieces::Small,
            _ => return Err("TERRAIN_PIECES must be `wide` or `small`".to_string()),
        };
        let terrain_textures = match optional("TERRAIN_TEXTURES", "roblox").trim().to_ascii_lowercase().as_str() {
            "roblox" => rbx_map::terrain::Textures::Roblox,
            "painted" => rbx_map::terrain::Textures::Painted,
            _ => return Err("TERRAIN_TEXTURES must be `roblox` or `painted`".to_string()),
        };
        let light_boost = optional("LIGHT_BOOST", "0")
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|b| b.is_finite() && *b >= 0.0)
            .ok_or_else(|| "LIGHT_BOOST must be a number, 0 or more".to_string())?;

        Ok(Config {
            discord_token,
            public_base_url,
            http_bind,
            http_max_inflight,
            asset_cache_dir: data_dir.clone(),
            data_dir,
            allowed_ips,
            trusted_proxies,
            client_ip_header,
            handler_role_id,
            handler_roles,
            upload_max_bytes,
            storage_max_bytes,
            max_maps,
            guild_storage_max_bytes,
            guild_max_maps,
            user_max_maps,
            upload_queue,
            rate_limit_per_min,
            roblox_api_key,
            upload_proxy_url,
            upload_proxy_token,
            roblox_creator_group_id,
            terrain_colliders,
            terrain_pieces,
            terrain_textures,
            mesh_collision,
            light_boost,
        })
    }
}

fn optional(key: &str, default: &str) -> String {
    match std::env::var(key) {
        Ok(v) if !v.trim().is_empty() => v,
        _ => default.to_string(),
    }
}

fn upload_proxy_from_env() -> Result<(Option<String>, Option<String>), String> {
    upload_proxy_config(
        &optional("UPLOAD_PROXY_URL", ""),
        &optional("UPLOAD_PROXY_TOKEN", ""),
    )
}

fn upload_max_bytes_from_env() -> Result<u64, String> {
    let upload_max_mb: u64 = optional("UPLOAD_MAX_MB", "100")
        .trim()
        .parse()
        .ok()
        .filter(|&mb| mb > 0)
        .ok_or_else(|| "UPLOAD_MAX_MB must be a positive whole number".to_string())?;
    upload_max_mb
        .checked_mul(1024 * 1024)
        .ok_or_else(|| "UPLOAD_MAX_MB is too large".to_string())
}

/// Download settings for `local-convert --url`, read without requiring the
/// Discord configuration. Uses the same `UPLOAD_MAX_MB` and private proxy
/// settings as `/upload-url`, and fails closed on a partial proxy setup so a
/// link import can never silently fall back to direct egress.
pub(crate) fn download_config_from_env() -> Result<(u64, Option<String>, Option<String>), String> {
    let _ = dotenvy::dotenv();
    let upload_max_bytes = upload_max_bytes_from_env()?;
    let (upload_proxy_url, upload_proxy_token) = upload_proxy_from_env()?;
    Ok((upload_max_bytes, upload_proxy_url, upload_proxy_token))
}

fn upload_proxy_config(url: &str, token: &str) -> Result<(Option<String>, Option<String>), String> {
    let url = url.trim();
    let token = token.trim();
    match (url.is_empty(), token.is_empty()) {
        (true, true) => return Ok((None, None)),
        (true, false) => return Err("UPLOAD_PROXY_TOKEN requires UPLOAD_PROXY_URL".into()),
        (false, true) => return Err("UPLOAD_PROXY_URL requires UPLOAD_PROXY_TOKEN".into()),
        (false, false) => {}
    }
    if token.len() < 32 || !token.is_ascii() {
        return Err("UPLOAD_PROXY_TOKEN must be at least 32 ASCII characters".into());
    }
    let parsed = url::Url::parse(url).map_err(|_| "UPLOAD_PROXY_URL is not a valid URL".to_string())?;
    if parsed.scheme() != "https"
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err("UPLOAD_PROXY_URL must be an HTTPS endpoint without credentials, query or fragment".into());
    }
    Ok((Some(url.trim_end_matches('/').to_string()), Some(token.to_string())))
}

fn require(key: &str) -> Result<String, String> {
    match std::env::var(key) {
        Ok(v) if !v.trim().is_empty() => Ok(v),
        _ => Err(format!("missing required environment variable {key}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_proxy_config_requires_a_private_https_pair() {
        assert_eq!(upload_proxy_config("", "").unwrap(), (None, None));
        let token = "x".repeat(32);
        let (url, configured_token) = upload_proxy_config(
            " https://proxy.example/fetch/ ",
            &format!("  {token}  "),
        )
        .unwrap();
        assert_eq!(url.as_deref(), Some("https://proxy.example/fetch"));
        assert_eq!(configured_token.as_deref(), Some(token.as_str()));
        for (url, token) in [
            ("https://proxy.example/fetch", ""),
            ("", &token),
            ("http://proxy.example/fetch", &token),
            ("https://user:pass@proxy.example/fetch", &token),
            ("https://proxy.example/fetch?token=bad", &token),
            ("https://proxy.example/fetch", "short"),
            ("https://proxy.example/fetch", &"é".repeat(32)),
        ] {
            assert!(upload_proxy_config(url, token).is_err(), "{url}");
        }
    }

    #[test]
    fn local_defaults_are_private_and_debug_redacts_secrets() {
        let mut config = Config::local(
            PathBuf::from("./local-data"),
            "https://maps.example/".into(),
            "127.0.0.1:8787".into(),
            Some("roblox-secret".into()),
            Some(123456789),
        );
        assert_eq!(config.public_base_url, "https://maps.example");
        assert!(config.allowed_ips.is_none());
        assert_eq!(config.rate_limit_per_min, 120);
        assert_eq!(config.light_boost, 0.0, "lights must keep their map values");
        assert_eq!(config.roblox_creator_group_id, Some(123456789));
        config.discord_token = "discord-secret".into();
        config.upload_proxy_url = Some("https://proxy.example/fetch".into());
        config.upload_proxy_token = Some("upload-proxy-secret".into());
        let debug = format!("{config:?}");
        assert!(!debug.contains("roblox-secret"));
        assert!(!debug.contains("discord-secret"));
        assert!(!debug.contains("upload-proxy-secret"));
        assert!(debug.contains("[redacted]"));
    }
}
