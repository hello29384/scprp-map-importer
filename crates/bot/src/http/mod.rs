//! The HTTP API the in-game addon talks to.
//!
//! Three endpoints, all authenticated by `Authorization: Bearer <token>` where
//! the token identifies the map:
//!
//! * `GET /v1/manifest[?id=<id>]` -> `{schema:1, id, name, total, origin:[x,y,z], version}`.
//!   An explicit id is only served when the caller may manage that map (node
//!   sessions and their map tokens); anything else answers the same 404 as an
//!   unknown endpoint so no other map's existence is disclosed.
//! * `GET /v1/signs?id=<id>` -> `{schema:1, id, signs:[[row, row], ...]}`,
//!   the SurfaceGui rows whose text the addon builds when it loads a map
//! * `GET /v1/batch?id=<id>&start=<cursor>&limit=<n>[&v=2]` ->
//!   `{schema:1, id, start, next, done, items:[...], groups:[...]}`, where
//!   `groups` holds the Model/Folder groups the page's items sit in (see
//!   [`crate::storage::page_groups`]); it is empty for maps stored before
//!   grouping. With `v=2` (scripts made since pages were added) rows come in
//!   the lean form ([`crate::storage::lean_row`]), otherwise with all 17
//!   fields.
//!
//! Batch responses satisfy the loader's invariants exactly: `start` echoes the
//! request cursor, `1 <= #items <= min(limit, 2000)`, `next == start + #items`,
//! `next <= total`, `done == (next == total)`, and a page is never empty.
//! Pages are stored ready-made in 500-row files (see [`crate::storage`]); a
//! request starting mid-page (a resumed load) gets the rest of that page.
//! A `limit` over 500 joins consecutive pages, so current scripts ask for four
//! pages at once and spend far less time on round trips.
//!
//! Replies are gzip-compressed for callers that accept it (a page shrinks
//! about 10x). Every route (including `/healthz`) is limited to
//! `ALLOWED_IPS`, which defaults to Roblox's ranges (see [`allow`]).

pub mod allow;

use crate::node::{self, NodeState};
use crate::storage::{node_can_manage, safe_map_id, AppState, MapMeta, MAX_BATCH, PAGE};
use axum::{
    extract::{Query, Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;
use tower_http::compression::CompressionLayer;

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/v1/manifest", get(manifest))
        .route("/v1/signs", get(signs))
        .route("/v1/batch", get(batch))
        .route("/healthz", get(health))
        .fallback(not_found)
        .layer(CompressionLayer::new())
        .layer(middleware::from_fn_with_state(state.clone(), allow::only_allowed))
        .layer(middleware::from_fn(log_requests))
        .with_state(state)
}

/// Node mode serves the same map API, plus the setup/upload endpoints and the
/// session-token management routes (`GET /v1/maps`, `GET /v1/addon`,
/// `DELETE /v1/map/<id>`). The allowlist, compression and logging are
/// identical; a node's default allowlist is `any` because every non-public
/// route still needs a bearer token.
pub fn node_router(state: Arc<NodeState>) -> Router {
    Router::new()
        .route("/v1/manifest", get(manifest_node))
        .route("/v1/signs", get(signs_node))
        .route("/v1/batch", get(batch_node))
        .route("/v1/activate", post(node::activate))
        .route("/v1/upload", post(node::upload))
        .route("/v1/import", post(node::import))
        .route("/v1/jobs", post(node::jobs))
        .route(
            "/v1/job/:id",
            get(node::job_status).delete(node::job_delete),
        )
        .route("/v1/status", get(node::status))
        .route("/v1/maps", get(node::maps))
        .route("/v1/addon", get(node::addon))
        .route("/v1/map/:id", delete(node::delete_map))
        .route("/healthz", get(health))
        .fallback(not_found)
        .layer(CompressionLayer::new())
        .layer(middleware::from_fn_with_state(
            state.clone(),
            allow::only_allowed,
        ))
        .layer(middleware::from_fn(log_requests))
        .with_state(state)
}

async fn manifest_node(
    State(node): State<Arc<NodeState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if node::session_revoked(&node, &headers).await {
        return err(StatusCode::UNAUTHORIZED, "Unauthorized");
    }
    // Keep the bearer check ahead of any id lookup, exactly as on the no-id
    // path: an unauthenticated caller never learns whether an id exists.
    if bearer(&headers).is_none() {
        return err(StatusCode::UNAUTHORIZED, "Unauthorized");
    }
    // The session (or a map token of the same owner) may ask for a different
    // map of theirs. Authorise it before touching the map; every refusal is
    // indistinguishable from an unknown path. The no-id path keeps the exact
    // map-token flow below.
    if let Some(id) = q.get("id") {
        let Some(meta) = node_manifest_meta(&node, &headers, id).await else {
            return err(StatusCode::NOT_FOUND, "Unknown endpoint");
        };
        let Some(_slot) = node.app.page_slot(&meta.id).await else {
            return too_many();
        };
        return manifest_reply(&meta);
    }
    manifest_inner(&node.app, &headers, &q).await
}

/// Authorise an explicit manifest id in node mode. A signed session token is
/// checked with the same owner/tier helper as the other node management routes;
/// a plain map bearer token is resolved through the node owner of its own map,
/// so an addon can switch between maps installed by the same session. Unowned,
/// foreign and malformed ids are all refused the same way.
async fn node_manifest_meta(node: &NodeState, headers: &HeaderMap, id: &str) -> Option<MapMeta> {
    if !safe_map_id(id) {
        return None;
    }
    let meta = node.app.meta(id).await?;
    let token = bearer(headers)?;
    if let Some(claims) = node::verify_token(&node.config.token_secret, &token) {
        let owner = node::sub_key(&claims.sub);
        return node_can_manage(&meta, &owner, claims.tier == "trusted").then_some(meta);
    }
    let own_id = node.app.id_for_token(&token).await?;
    let own = node.app.meta(&own_id).await?;
    let owner = own.node_sub.as_deref()?;
    node_can_manage(&meta, owner, false).then_some(meta)
}

async fn signs_node(
    State(node): State<Arc<NodeState>>,
    headers: HeaderMap,
    query: Query<HashMap<String, String>>,
) -> Response {
    if node::session_revoked(&node, &headers).await {
        return err(StatusCode::UNAUTHORIZED, "Unauthorized");
    }
    signs_inner(&node.app, &headers, &query).await
}

async fn batch_node(
    State(node): State<Arc<NodeState>>,
    headers: HeaderMap,
    query: Query<HashMap<String, String>>,
) -> Response {
    if node::session_revoked(&node, &headers).await {
        return err(StatusCode::UNAUTHORIZED, "Unauthorized");
    }
    batch_inner(&node.app, &headers, &query).await
}

/// Log each request (the bot has no logger; `bot.log` is its stderr), with
/// what it took and the status. `/healthz` successes stay quiet.
async fn log_requests(req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let uri = req.uri().clone();
    let started = Instant::now();
    let response = next.run(req).await;
    let status = response.status();
    if !(method == Method::GET && uri.path() == "/healthz" && status.is_success()) {
        eprintln!(
            "HTTP {method} {uri} -> {} ({:.1} ms)",
            status.as_u16(),
            started.elapsed().as_secs_f64() * 1000.0,
        );
    }
    response
}

async fn health() -> &'static str {
    "ok"
}

async fn not_found() -> Response {
    err(StatusCode::NOT_FOUND, "Unknown endpoint")
}

/// Build a JSON error body with the given status. The addon recognises the
/// `error` string (e.g. "Unauthorized", "Unknown endpoint") as well as the HTTP
/// status code.
pub(crate) fn err(status: StatusCode, msg: &str) -> Response {
    (status, Json(json!({ "error": msg }))).into_response()
}

/// A per-map in-flight cap was hit; the loader can retry a moment later.
fn too_many() -> Response {
    let mut response = err(StatusCode::TOO_MANY_REQUESTS, "Too many requests");
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    response
}

/// Extract the bearer token from the Authorization header.
pub(crate) fn bearer(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let token = raw
        .strip_prefix("Bearer ")
        .or_else(|| raw.strip_prefix("bearer "))?;
    let token = token.trim();
    if token.is_empty() {
        None
    } else {
        Some(token.to_string())
    }
}

async fn manifest(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    manifest_inner(&state, &headers, &q).await
}

/// Shared by the map-only and node routers. In map-only mode a token names
/// exactly one map: an explicit id must be that map or the reply is a 404, so a
/// leaked token cannot probe another owner's manifest.
pub(crate) async fn manifest_inner(
    state: &AppState,
    headers: &HeaderMap,
    q: &HashMap<String, String>,
) -> Response {
    let token = match bearer(headers) {
        Some(t) => t,
        None => return err(StatusCode::UNAUTHORIZED, "Unauthorized"),
    };
    let id = match state.id_for_token(&token).await {
        Some(i) => i,
        None => return err(StatusCode::UNAUTHORIZED, "Unauthorized"),
    };
    if q.get("id").is_some_and(|req| req != &id) {
        return err(StatusCode::NOT_FOUND, "Unknown endpoint");
    }
    let Some(_slot) = state.page_slot(&id).await else {
        return too_many();
    };
    let meta = match state.meta(&id).await {
        Some(m) => m,
        None => return err(StatusCode::NOT_FOUND, "Unknown endpoint"),
    };

    manifest_reply(&meta)
}

/// The one manifest wire shape, shared by the token and authorised-id paths.
fn manifest_reply(meta: &MapMeta) -> Response {
    Json(json!({
        "schema": 1,
        "id": meta.id,
        "name": meta.name,
        "total": meta.total,
        "origin": [meta.origin[0], meta.origin[1], meta.origin[2]],
        "version": meta.version,
    }))
    .into_response()
}

async fn signs(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    signs_inner(&state, &headers, &q).await
}

/// Shared by the map-only and node routers; no behaviour changes here. A node
/// wraps this with its session-revocation check, as it does for manifest/batch.
pub(crate) async fn signs_inner(
    state: &AppState,
    headers: &HeaderMap,
    q: &HashMap<String, String>,
) -> Response {
    let token = match bearer(headers) {
        Some(t) => t,
        None => return err(StatusCode::UNAUTHORIZED, "Unauthorized"),
    };
    let id = match state.id_for_token(&token).await {
        Some(i) => i,
        None => return err(StatusCode::UNAUTHORIZED, "Unauthorized"),
    };
    let Some(_slot) = state.page_slot(&id).await else {
        return too_many();
    };
    let meta = match state.meta(&id).await {
        Some(m) => m,
        None => return err(StatusCode::NOT_FOUND, "Unknown endpoint"),
    };

    // Same guard as /v1/batch: the id must match the token's map, so an old
    // script can't read another map's signs after a revision change.
    let req_id = q.get("id").map(String::as_str).unwrap_or("");
    if req_id != meta.id {
        return err(StatusCode::CONFLICT, "revision changed");
    }

    match state.signs_reply(&meta).await {
        Ok(body) => ([(header::CONTENT_TYPE, "application/json")], body).into_response(),
        Err(e) => {
            eprintln!("map {}: could not load signs: {e}", meta.id);
            err(StatusCode::INTERNAL_SERVER_ERROR, "could not load signs")
        }
    }
}

async fn batch(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    batch_inner(&state, &headers, &q).await
}

/// Shared by the map-only and node routers; no behaviour changes here.
pub(crate) async fn batch_inner(
    state: &AppState,
    headers: &HeaderMap,
    q: &HashMap<String, String>,
) -> Response {
    let token = match bearer(headers) {
        Some(t) => t,
        None => return err(StatusCode::UNAUTHORIZED, "Unauthorized"),
    };
    let id = match state.id_for_token(&token).await {
        Some(i) => i,
        None => return err(StatusCode::UNAUTHORIZED, "Unauthorized"),
    };
    let Some(_slot) = state.page_slot(&id).await else {
        return too_many();
    };
    let meta = match state.meta(&id).await {
        Some(m) => m,
        None => return err(StatusCode::NOT_FOUND, "Unknown endpoint"),
    };

    // The id query param must match the token's map (guards against a stale
    // manifest / revision change).
    let req_id = q.get("id").map(String::as_str).unwrap_or("");
    if req_id != meta.id {
        return err(StatusCode::CONFLICT, "revision changed");
    }

    let start: usize = match q.get("start").and_then(|s| s.parse().ok()) {
        Some(v) => v,
        None => return err(StatusCode::BAD_REQUEST, "bad start"),
    };
    let limit: usize = match q.get("limit") {
        Some(s) => match s.parse().ok() {
            Some(v) => v,
            None => return err(StatusCode::BAD_REQUEST, "bad limit"),
        },
        None => PAGE,
    };
    if limit == 0 {
        return err(StatusCode::BAD_REQUEST, "bad limit");
    }
    let limit = limit.min(MAX_BATCH);

    if start >= meta.total {
        // Nothing to return; the loader stops when a batch reports done.
        return err(StatusCode::BAD_REQUEST, "cursor past end");
    }

    let lean = q.get("v").is_some_and(|v| v == "2");
    match state.page(&meta, start, limit, lean).await {
        Ok(body) => ([(header::CONTENT_TYPE, "application/json")], body).into_response(),
        Err(e) => {
            // The details belong in the log, not in a reply to the game.
            eprintln!("map {}: could not load page at {start}: {e}", meta.id);
            err(StatusCode::INTERNAL_SERVER_ERROR, "could not load page")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, NodeConfig};
    use crate::storage::{private_dir_all, private_write};
    use axum::body::{to_bytes, Body};
    use axum::http::Method;
    use serde_json::Value;
    use sha2::{Digest, Sha256};
    use std::net::SocketAddr;
    use std::path::{Path, PathBuf};
    use tower::ServiceExt;

    const TEMPLATE: &str = include_str!("../../assets/HttpMapLoader.lua.in");
    const SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "scprp-manifest-{tag}-{}-{:016x}",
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

    fn local_config(dir: &Path) -> Config {
        let mut config = Config::local(
            dir.to_path_buf(),
            "https://maps.example".into(),
            "127.0.0.1:0".into(),
            None,
            None,
        );
        config.rate_limit_per_min = 0;
        config.trusted_proxies = Vec::new();
        config
    }

    fn node_config(dir: &Path) -> NodeConfig {
        let mut admin_hash = [0u8; 32];
        admin_hash.copy_from_slice(&Sha256::digest(b"setup-code"));
        NodeConfig {
            public_base_url: "https://maps.example".into(),
            data_dir: dir.to_path_buf(),
            asset_cache_dir: dir.to_path_buf(),
            http_bind: "127.0.0.1:0".into(),
            admin_hash,
            token_secret: SECRET.to_vec(),
            token_ttl_secs: 3600,
            max_upload_bytes: 1024 * 1024,
            user_max_maps: 5,
            user_max_bytes: 256 * 1024 * 1024,
            revoked_file: dir.join("node-revoked.txt"),
            roblox_api_key: String::new(),
            max_convert: 1,
            queue_max: 1,
            convert_timeout_secs: 60,
            child_memory_mb: 1024,
            user_inflight: 1,
            job_ttl_secs: 1800,
            job_result_ttl_secs: 600,
            storage_max_bytes: 64 * 1024 * 1024,
            max_maps: 100,
            max_ids_per_ip_per_day: 50,
            max_activations_per_day: 200,
            identity_file: dir.join("node-identities.json"),
            allowed_ips: None,
            trusted_proxies: Vec::new(),
            client_ip_header: "x-forwarded-for".into(),
        }
    }

    fn map_meta(id: &str, token: &str, node_sub: Option<&str>, origin: [f64; 3]) -> MapMeta {
        MapMeta {
            id: id.into(),
            name: "Workspace".into(),
            origin,
            total: 1,
            token: token.into(),
            guild_id: 0,
            owner_id: 0,
            source_parts: 1,
            exported_parts: 1,
            skipped_parts: 0,
            unique_mesh_ids: 0,
            lights: 0,
            groups: 0,
            surface_guis: 0,
            signs: 0,
            issue_counts: Default::default(),
            warnings: Vec::new(),
            created_at: 0,
            version: 7,
            converter: "test".into(),
            node_sub: node_sub.map(str::to_string),
        }
    }

    async fn seed(state: &AppState, meta: &MapMeta) {
        let dir = state.config.data_dir.join("maps").join(&meta.id);
        private_dir_all(&dir.join("pages")).unwrap();
        private_write(&dir.join("meta.json"), &serde_json::to_vec(meta).unwrap()).unwrap();
        assert!(state.load_one(&meta.id).await.unwrap().is_some());
    }

    fn get(uri: &str, token: Option<&str>) -> Request<Body> {
        let mut builder = Request::builder().method(Method::GET).uri(uri);
        if let Some(token) = token {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let mut request = builder.body(Body::empty()).unwrap();
        request.extensions_mut().insert(axum::extract::ConnectInfo(
            SocketAddr::from(([127, 0, 0, 1], 12345)),
        ));
        request
    }

    async fn reply(response: Response) -> (StatusCode, Value) {
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    #[tokio::test]
    async fn map_only_manifest_refuses_a_foreign_id() {
        let scratch = Scratch::new("map-only");
        let state = Arc::new(AppState::new(local_config(&scratch.0), TEMPLATE));
        let a = map_meta("aaa111", "token-a", None, [1.0, 2.0, 3.0]);
        let b = map_meta("bbb222", "token-b", None, [4.0, 5.0, 6.0]);
        seed(&state, &a).await;
        seed(&state, &b).await;
        let app = router(state);

        for (uri, token) in [
            ("/v1/manifest?id=bbb222", Some("token-a")),
            ("/v1/manifest?id=missing", Some("token-a")),
            ("/v1/manifest?id=aaa111", Some("token-b")),
        ] {
            let (status, body) = reply(app.clone().oneshot(get(uri, token)).await.unwrap()).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri} {token:?}");
            assert_eq!(body, json!({"error": "Unknown endpoint"}), "{uri}");
        }
        let (status, body) = reply(app.clone().oneshot(get("/v1/manifest?id=aaa111", Some("token-a"))).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({
            "schema": 1, "id": "aaa111", "name": "Workspace", "total": 1,
            "origin": [1.0, 2.0, 3.0], "version": 7,
        }));
        let (status, _) = reply(app.clone().oneshot(get("/v1/manifest", Some("token-a"))).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "the no-id path must be unchanged");
        let (status, _) = reply(app.oneshot(get("/v1/manifest?id=aaa111", None)).await.unwrap()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "auth still runs first");
    }

    #[tokio::test]
    async fn node_manifest_authorises_other_ids_for_the_session_owner() {
        let scratch = Scratch::new("node");
        let config = node_config(&scratch.0);
        let app = Arc::new(AppState::new(config.app_config(), TEMPLATE));
        let owner_a = node::sub_key("client-a");
        let owner_b = node::sub_key("client-b");
        let a1 = map_meta("aaa111", "token-a1", Some(&owner_a), [1.0, 2.0, 3.0]);
        let a2 = map_meta("aab222", "token-a2", Some(&owner_a), [7.0, 8.0, 9.0]);
        let b1 = map_meta("bbb222", "token-b1", Some(&owner_b), [4.0, 5.0, 6.0]);
        seed(&app, &a1).await;
        seed(&app, &a2).await;
        seed(&app, &b1).await;
        let node = Arc::new(NodeState::new(app, config));
        let service = node_router(node);
        let (session_a, _) = node::issue_token(SECRET, "client-a", 3600);

        let (status, body) = reply(service.clone().oneshot(get("/v1/manifest?id=aab222", Some("token-a1"))).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "a map token may read its owner's other map");
        assert_eq!(body["id"], "aab222");
        assert_eq!(body["origin"], json!([7.0, 8.0, 9.0]));
        assert_eq!(body["version"], 7);

        let (status, body) = reply(service.clone().oneshot(get("/v1/manifest?id=aab222", Some(&session_a))).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "a session may read a map it owns");
        assert_eq!(body["id"], "aab222");

        for (uri, token) in [
            ("/v1/manifest?id=bbb222", Some("token-a1")),
            ("/v1/manifest?id=bbb222", Some(&session_a)),
            ("/v1/manifest?id=missing", Some("token-a1")),
        ] {
            let (status, body) = reply(service.clone().oneshot(get(uri, token)).await.unwrap()).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
            assert_eq!(body, json!({"error": "Unknown endpoint"}), "{uri}");
        }
        let (status, _) = reply(service.clone().oneshot(get("/v1/manifest", Some("token-a1"))).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "the no-id path must be unchanged");
        let (status, _) = reply(service.oneshot(get("/v1/manifest", Some(&session_a))).await.unwrap()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "a session token is not a map token");
    }
}
