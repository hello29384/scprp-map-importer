# Architecture

This document is the high-level map of the project. For the detailed
engineering log, measurements and known limitations, read
the project documentation.

## Goal and constraints

Turn an uploaded Roblox place/model file into a browser-independent SCP:RP
server addon that rebuilds the map in game over HTTP.

Hard constraints that shape the design:

- The in-game addon sandbox cannot run arbitrary scripts, create terrain, or
  create `MeshPart`s with an arbitrary mesh id. Static geometry has to become
  Parts with `SpecialMesh`/textures, plus invisible collider Parts.
- The addon has a paste-size limit and a per-frame work budget. Work must be
  paged, compressed and spread over frames.
- Roblox assets (terrain meshes, union meshes, double-sided copies, images)
  must be uploaded to Roblox and may be in moderation before they render.
- Uploaded files are untrusted input: parsing must never execute place
  scripts, and should bound memory/time.

## Data flow

```text
Discord /upload ────────────────┐
Discord /upload-url ────────────┤ (optional private Worker fetch proxy)
Desktop local_app.py drop ──────┤
                               v
                     bot local-convert / storage::add_map
                               |
                               v
                   rbx_map::load + asset pipelines
                               |
                               v
                 DATA_DIR/maps/<id>/ pages + metadata
                               |
                ┌──────────────┴──────────────┐
                v                             v
     lua_obfuscate::build_addon        bot local-serve / HTTP API
                │                             │
                │                    loopback bind → tunnel/proxy
                │                             │
                └──────── SCP:RP loader ◄──────┘
```

## Crates and modules

| Path | Responsibility |
| --- | --- |
| `crates/rbx-map` | `.rbxl`/`.rbxlx` parsing and conversion into runtime rows. No network, no Discord. |
| `crates/lua-obfuscate` | Fills/minifies the addon template; self-checking lexer/renamer. |
| `crates/bot` | Discord commands, upload pipeline, on-disk storage, HTTP server, Roblox asset uploads. |
| `crates/bot/src/local.rs` | Headless `local-convert` / `local-serve` modes used by the desktop app. |
| `worker/` | Private Cloudflare Worker that fetches `/upload-url` targets and streams responses without exposing bot egress. |
| `local_app.py` | Dark-themed Tkinter drop zone, settings, script display and subprocess/tunnel lifecycle. |
| `crates/bot/assets/HttpMapLoader.lua.in` | In-game loader template (embedded at build time). |
| `crates/rbx-map/src/binary.rs`, `xml.rs`, `compress.rs` | Untrusted-input readers. |
| `crates/rbx-map/src/convert.rs` | Geometry normaliser: rows, groups, decals, GUIs, lights, unions. |
| `crates/rbx-map/src/terrain*` | Terrain decode, meshes, textures, colliders and audits. |
| `crates/rbx-map/src/{unions,csg,slab,physics}` | Union reconstruction, carving and collision shapes. |
| `crates/bot/src/storage.rs` | Upload orchestration, map layout, pages, preview, indexes. |
| `crates/bot/src/http/` | Manifest/batch API, IP allowlist, compression, per-map cap, per-IP rate limit. |
| `crates/bot/src/{terrain_assets,union_assets,double_sided,carved_meshes}` | Roblox asset pipelines. |

## Stored map layout

```text
DATA_DIR/
  maps/<id>/
    map.rbxl          original upload
    meta.json         MapMeta: root, origin, counts, token, guild, owner, warnings, converter
    groups.json       Model/Folder groups
    signs.json        rows with SurfaceGuis (baked into the script)
    pages/<n>.json    ready-made /v1/batch replies, 500 lean rows each
    preview.png       top-down preview (new uploads)
  unions/             cached union assets
  terrain_assets/     cached terrain meshes/textures by content hash + creator
  addons/             private convenience copies containing map bearer tokens
```

`<id>` starts as a hash of the file content. An explicit `root:` upload appends
a hash of the root path, so multiple roots of one file are separate maps.
`CONVERTER_VERSION` (a build-time hash of converter sources) is stored in
`meta.json`; re-uploading a file converted by older code re-converts it under
the same token/id. On Unix, local data directories are `0700` and files are
`0600`; Windows paths use current-user-only DACLs. The desktop app writes a
private nested `.gitignore` (`*` and `!.gitignore`) into a custom data folder and
refuses to use a Git repository root as that folder.

Asset uploads use `ROBLOX_CREATOR_GROUP_ID` (or the desktop Settings /
`--creator-group-id` equivalent) when configured; otherwise they introspect the
API key owner's user ID. Caches under `terrain_assets/` are namespaced by
creator, so switching creators causes separate uploads. Outer public Roblox
labels remain `displayName: Model|Image` with an empty description. Generated
glTF asset metadata contains only `version: "2.0"`, and its node/mesh names are
`Mesh`; no generator or project string is embedded. Persisted network/upload
errors contain only safe status/category information, never raw response bodies,
operation error objects, or signed/full request URLs.

## Wire protocol

The `/v1/*` routes require `Authorization: Bearer <token>`; the token identifies
one map. `/healthz` is public. In the Discord deployment the IP allowlist is
applied before routing; the local server instead binds loopback and relies on
the tunnel/proxy. Responses are gzip-compressed for callers that accept it.

- `GET /v1/manifest` → `{schema:1, id, name, total, origin}`.
- `GET /v1/batch?id=<id>&start=<n>&limit=<n>[&v=2]` →
  `{schema:1, id, start, next, done, items, groups}`.

Invariants enforced server-side and checked by the loader:

- `start` equals the requested cursor;
- `1 <= #items <= min(limit, MAX_BATCH)` (`MAX_BATCH` is 2000);
- `next == start + #items`, `next <= total`, `done == (next == total)`;
- pages are never empty;
- `id` matches the token's map.

Rows are stored lean (defaults omitted) and joined across up to four stored
pages per reply. Older scripts ask for 500 rows and still get one page. A
request starting mid-page (a resumed load) gets the rest of that page.

## Addon lifecycle

1. The script is pasted into an SCP:RP server addon and enabled continuously.
2. Startup builds baked sign parts (text can only be set at startup),
   registers ten `:addoncommands` buttons (each routing into the same
   `command()` dispatcher) and, when `event` exists, the `chatted` handler.
3. `!mapload` fetches the manifest, then pages/batches, building parts under a
   20 ms/frame budget and prefetching ahead.
4. Each row is styled, decorated (mesh, decals, lights, SurfaceGuis), placed in
   its group, and reference-linked for `!mapclear`.
5. `!mapstop`/`!mapload` resume from the persisted cursor; `!mapclear` removes
   the import; `!maphere` moves it.

## Invariants to preserve

- `rbx_map` must not execute or evaluate place scripts; only allow-listed
  classes/properties are decoded.
- `verify` compares conversion output to a reference export, so changes to
  conversion must be deliberate and documented.
- Wire rows/pages must keep the invariants above or every shipped script can
  stall. Add tests when changing `storage::page`, lean/full rows or the loader.
- The addon sandbox forbids `MeshPart.MeshId` writes and terrain edits. Do not
  design features that require them.
- Roblox asset uploads are cached by content and creator; changing generated
  bytes or creator creates new assets and may wait on moderation.
- `order_near_origin` uses each row's oriented box so large terrain pieces
  covering the spawn are loaded first.
- Rebuilt/carved geometry, colliders and z-fighting separation interact:
  run the relevant audits after touching them.

## Local desktop lifecycle

1. `local_app.py` accepts one dropped place file and starts `local-convert` with
   a per-user data directory. A custom folder is private, gets a nested
   `.gitignore`, and cannot be a Git repository root. The optional Roblox key is
   sent once over stdin with `--api-key-stdin`, never in arguments, environments,
   settings, logs or the addon. Child environments strip every `TUNNEL_*`,
   `CLOUDFLARE_*` and `CF_*` variable plus `ROBLOX_API_KEY`, `DISCORD_TOKEN`,
   `DUCKDNS_TOKEN`, `SECRET_ID` and `SESSION_TOKEN_ID`.
2. `local-convert` always rebuilds the selected map under its existing id/token,
   so adding or correcting a key takes effect without deleting old data. Its
   stdout reports map metadata but not the bearer token; the token remains in
   private map metadata and the final addon.
3. The app starts `local-serve --public-url-stdin`. Rust binds loopback first and
   prints the chosen address before waiting for the URL.
4. Only after a successful bind does the app start `cloudflared` (or use the
   configured manual URL), then writes the URL to the server's stdin. Named
   tunnels preflight version 2025.4.0+ and run
   `cloudflared tunnel --config /dev/null --no-autoupdate --loglevel info run --token-file <path>`.
   The token file lives in a private OS-temporary directory, not the data
   folder: POSIX modes are `0700`/`0600`, and Windows uses a current-user-only
   DACL via `icacls`. It is deleted after registration, failure or shutdown;
   stale current-user directories older than one hour are cleaned on the next
   start. The token never enters arguments, environments, settings or logs. The explicit empty config and
   stripped `TUNNEL_*` variables prevent ambient config/token, logfile and debug overrides.
5. Rust loads only the selected map, writes the final addon with the public URL
   and map token, prints `ready`, and serves `/v1/manifest` and `/v1/batch` with
   the default 120 requests/minute per caller IP limit. The GUI's **Save .lua**
   action refuses destinations inside any Git worktree.
6. Stop, window close, Ctrl+C and SIGTERM terminate server, tunnel and converter
   in that order. Output-reader threads are joined before the in-memory secret
   sentinels are cleared; recursive event redaction covers nested payloads and
   shutdown echoes. The desktop app never binds a public socket itself.

## Testing and audits

```bash
cargo test --workspace
cargo clippy --workspace --all-targets
cargo build --release -p bot
python3 -m unittest discover -s tests -p 'test_local_app.py' -v
```

The Linux desktop CI job installs the hash-pinned
`requirements-local-app-dev.txt` (runtime dependency plus Black) and runs under
Xvfb. A separate Windows desktop job uses the hash-pinned runtime
`requirements-local-app.txt`; launchers use that runtime file too.

Real-map and audit tests are `#[ignore]`d and take a map path/API key via the
test process environment (for example
`MAP=... cargo test -p bot --release real_map -- --ignored`). This is separate
from the desktop app, which sends its key over stdin.
The terrain audit suite under `crates/rbx-map/src/terrain/audit.rs` measures
coverage, slope fit, holes and collider placement. See the project documentation for the
latest numbers and known gaps.

## Where to extend

- New Discord/HTTP command: `crates/bot/src/commands/`.
- Serving/pagination: `crates/bot/src/storage.rs`, `crates/bot/src/http/`.
- Local desktop/headless lifecycle: `local_app.py`, `crates/bot/src/local.rs`.
- New imported Roblox properties/classes: `rbx-map/src/binary_filter.rs`,
  `convert.rs`, and `bot/assets/HttpMapLoader.lua.in`.
- Terrain mesh/collider behaviour: `rbx-map/src/terrain.rs`.
- Union/CSG/collision: `rbx-map/src/{unions,csg,slab,physics}.rs`.
- Addon script generation: `lua-obfuscate/` and the template.

Keep the project documentation updated when changing behaviour that is not obvious from the
code, especially sandbox quirks and features not yet checked in game.
