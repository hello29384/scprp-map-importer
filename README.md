# SCP:RP Roblox Map Import Bot

A Rust Discord bot and local desktop app that turn a Roblox `.rbxl` map into a
self-contained SCP:RP loader addon. Upload through Discord or drop a file onto
the local app; the importer parses its geometry, stores it, and produces a
ready-to-paste Lua addon that streams the map into the game over HTTP.
The importer imports most of the map into SCP:RP, however things such as terrain,
complex unions or any other stuff will not look 1:1. More open source stuff will
come soon. 💝

**Your map, account and PC:** what this program sends over the network, what it
writes, what it asks for, and how to check each of those claims yourself —
[TRUST.md](TRUST.md).

## Public hosted service

A node ships with the app and is already selected, so the first import works
without configuring anything. It converts on that node, and the Roblox API key
used for it stays on the node rather than on your machine.
The app can also be run with a locally configured node or converter.
Custom nodes are supported too: add your own in **Settings → Nodes** and pick it
in the header (see [deploy/DOCKER.md](deploy/DOCKER.md) to self-host). See
[PUBLIC.md](PUBLIC.md) for how it works, privacy, quotas, acceptable use and
troubleshooting.

## Project status

The parser/converter, storage and Discord/HTTP bot are implemented and have a
large test suite. Several fidelity features are validated out-of-game but not
yet on a live SCP:RP server (terrain meshes/colliders, union meshes, lights,
signs, and the newer loading changes). Treat this as usable, still-evolving
software, and test important maps in game before relying on them.

What it does with your map, your credentials and your disk is documented, with
code references, in [TRUST.md](TRUST.md).

## Documentation

- [SETUP.md](SETUP.md) — beginner setup for Linux, Windows and macOS.
- [LOCAL_APP.md](LOCAL_APP.md) — drop-in local desktop importer; no Discord bot or VPS.
- [README.md](README.md) — deployment, commands and what is imported.
- [docs/LIMITATIONS.md](docs/LIMITATIONS.md) — engine, importer and deployment limits.
- [CHANGELOG.md](CHANGELOG.md) — release history.
- [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md) — community expectations.
- [ARCHITECTURE.md](ARCHITECTURE.md) — pipeline, storage, wire protocol and invariants.
- [CONTRIBUTING.md](CONTRIBUTING.md) — development, tests and pull requests.
- [SECURITY.md](SECURITY.md) — secrets, deployment hardening and reporting.
- [TRUST.md](TRUST.md) — what it sends, what it stores, and how to verify it.
- [LICENSE](LICENSE) — MIT.

## Local desktop app

Want to skip Discord and server setup? Use the local app:

```bash
./run-local-app.sh
# Windows: run-local-app.bat
```

Drop a `.rbxl`/`.rbxlx` file onto the dark-themed window. It converts the map,
starts a loopback HTTP server, publishes it through a Cloudflare quick tunnel,
a Cloudflare named tunnel, or your manually configured public URL, and displays
the ready-to-paste addon script. Root selection, Roblox API key, Roblox creator
group ID, tunnel, port and data folder live in **Settings**.

Where the map is converted depends on the provider. **Converting through a node
uploads the place file to that node's operator**, who converts it on their server
and holds the Roblox API key there; the app never holds one in that mode. **Local
conversion does not upload the place file**: only the assets the map refers to
are fetched from or uploaded to Roblox, and only if you opt in to your own key.
Deleting a map in the app removes it from the node, apart from the shared
Roblox asset caches and short-lived audit ids.

The app is local-first: no app account or centralized backend. The Roblox API
key stays in GUI memory until sent once over stdin to
`bot local-convert --api-key-stdin`; it is never placed in command-line
arguments, child environments, settings, logs, or the generated addon.
Named-tunnel tokens use a private OS-temporary `--token-file`, never arguments,
environments, settings, logs, the data folder, or the addon; this requires
cloudflared 2025.4.0+ and the version is checked before startup. POSIX token
directory/file modes are `0700`/`0600`; Windows uses current-user-only DACLs.
On Unix, data/settings directories are `0700`, files/addons are `0600`, and
launchers use `umask 077`; on Windows those paths are granted to the current
user, while permissions inherited from the parent folder remain. Child
environments strip every `TUNNEL_*`, `CLOUDFLARE_*` and
`CF_*` variable plus `ROBLOX_API_KEY`, `DISCORD_TOKEN`, `DUCKDNS_TOKEN`, `SECRET_ID` and `SESSION_TOKEN_ID`, and
tunnel processes run with `--loglevel info` without ambient tunnel log/debug
config.
The local API defaults to 120 requests/minute per caller IP. Conversion stdout
does not return the map bearer token. Set a dedicated **Roblox creator group
ID** in Settings if ownership linkage matters. Custom data folders get a
private nested `.gitignore` and cannot be Git repository roots; **Save .lua**
refuses Git worktrees. Keep the app online while SCP:RP loads the map.

Named-tunnel registration was tested, but the current tunnel has no ingress
configuration or assigned public hostname; DuckDNS still points to the VPS, so
named-tunnel ingress remains unverified. No live SCP:RP validation has been
performed for the desktop workflow.

See [LOCAL_APP.md](LOCAL_APP.md) for prerequisites, DuckDNS/TLS setup, security
properties, CLI modes and limitations.

### Downloadable desktop app

Releases attach the runnable desktop app and nothing else:

- `scprp-map-importer-linux-amd64` (Linux x86_64) and
  `scprp-map-importer-windows-amd64.exe` (Windows x64) — one self-contained
  file: Python, Tk and the matching `bot` converter are bundled, so no Python
  install, Rust or second download is needed. Run the file directly; on Linux
  `chmod +x` it first.
- `checksums.txt` — SHA-256 for both files above.
- The converter on its own (`bot-*`) and the app's source archives
  (`local-app-*.tar.gz`/`.zip`) are not published. Build either from the
  repository. There is no macOS executable; macOS users run the app from
  source (`./run-local-app.sh`).

What to know before running the executable:

- It is **not code-signed**. On Windows, SmartScreen may warn the first time
  ("More info" then "Run anyway" if you trust the checksum); antivirus
  heuristics sometimes flag unsigned PyInstaller programs, so compare the
  SHA-256 with `checksums.txt`. On Linux mark it executable and start it.
- The first start unpacks the bundle into a temporary folder (a few hundred MB,
  a moment's delay). Settings, data and maps stay in the app's usual private
  folder, never beside the executable.
- `cloudflared` is not bundled; install it (see [LOCAL_APP.md](LOCAL_APP.md)).
  Only the Cloudflare tunnel modes use it: without it they stop with
  "cloudflared was not found" and **Diagnostics** shows
  `cloudflared: not found`. The default node mode, and public URL mode, work
  without it.
- The bundled bot is the release's own; pass `--bot <path>` to use another.
  `--print-bot` prints which bot would be used and exits, which is also how
  the release checks each build.

## How it works

1. `/upload` receives a `.rbxl`. The bot parses it (no scripts are executed —
   only geometry classes/properties are decoded) and normalises every part into
   a compact record schema.
2. The map is stored on disk under `DATA_DIR/maps/<id>/` as ready-made pages
   of 500 parts, keyed by the file's content hash (so re-uploading the same
   file is idempotent). Rows are ordered by their box's distance from the
   map's origin (its spawn), nearest first, so the playable area builds before
   the far side of a big map; a large terrain piece covering the spawn counts
   as near even when its centre is far away.
3. The bot returns a minified loader addon with a per-map bearer token baked in.
4. In game, the addon calls this bot's HTTP API (`/v1/manifest` then paged
   `/v1/batch`, gzip-compressed when the caller accepts it) and rebuilds the
   map part by part. Current scripts fetch four stored pages (2000 parts) per
   request; older ones keep fetching one page.

## How it is made (implementation evidence)

This section walks the actual code path, so a reviewer can verify each claim
rather than trusting the summary. `ARCHITECTURE.md` is the shorter map; this is
the evidence trail.

### 1. Reading the uploaded file

- Entry point: `rbx_map::read_place` in `crates/rbx-map/src/lib.rs` checks the
  14-byte binary signature and chooses `binary::read_binary` or
  `xml::read_xml`.
- Binary files are read chunk by chunk (`INST`, `PROP`, `PRNT`, `SSTR`,
  `END`). Integers/referents are transposed byte planes with zigzag decoding;
  floats use Roblox's rotated-sign encoding; CFrames are either rotation ids or
  nine raw f32 values (`binary.rs`).
- Compressed chunks use LZ4 block or zstd (`compress.rs`). Output is capped at
  the declared uncompressed size, decompression runs in bounded batches, and
  uncompressed chunks are borrowed instead of copied.
- XML uses `roxmltree`, refuses DTD/entity declarations, checks nesting depth
  before parsing, and walks instances iteratively (`xml.rs`).
- Only allow-listed geometry classes/properties are decoded
  (`binary_filter.rs`). Place scripts are never executed or fully parsed.
- Evidence: `binary::tests::reads_plain_and_compressed_chunks_in_order`,
  `compress::tests::lz4_stops_at_the_declared_size`,
  `compress::tests::small_input_does_not_reserve_a_huge_claimed_size`,
  `xml::tests::overly_deep_trees_are_refused_before_parsing`,
  `xml::tests::dtds_are_refused_in_any_case`.

### 2. Turning instances into runtime rows

- `convert::convert` (`convert.rs`) picks the root (`select_root`), walks it in
  order (`descend`), and emits the 17-field record schema documented in
  the project documentation.
- Per part it resolves CFrame/Size/Color/Material, legacy BrickColors,
  MaterialVariants/MaterialService overrides, meshes and texture ids,
  SurfaceAppearance approximations, decals, six surfaces and collision.
- Groups mirror the Model/Folder tree; only groups that hold parts are kept.
- Origins, SpawnLocations, lights (including lights on Attachments), and
  SurfaceGuis/sign rows are collected.
- Unions, intersections and negates keep their asset references and optional
  collision stand-ins for the rebuild step.
- Evidence: the inline XML conversion tests in `convert.rs`, plus
  `verify` against a reference JSON (no fixture is committed).

### 3. Rebuilding Roblox-only assets

- Unions: `bot/src/union_assets.rs` downloads union assets with Open Cloud
  (`DATA_DIR/unions`), `rbx_map::unions` parses their parts, and
  `expand_union`/`slab`/`csg` rebuild, carve and colour them. Legacy CSG and
  newer mesh-data formats are detected and reported.
- Collision: `rbx_map::physics` reads `PhysicalConfigData` hulls; `slab` and
  `union_shape_colliders` make invisible collider parts where a mesh/union box
  would wall off an interior.
- Double-sided meshes: `bot/src/double_sided.rs` downloads marked meshes,
  writes back-facing triangles, uploads the copy, and swaps the mesh id;
  results are cached by content within the creator's cache namespace.
- Small unions/round carved pieces: `bot/src/carved_meshes.rs` uploads the
  shape and either uses the mesh or falls back to rebuilt parts.
- Terrain: `rbx_map/src/terrain.rs` decodes `SmoothGrid`, builds a surface
  mesh, simplifies it, and generates colliders; `bot/src/terrain_assets.rs`
  uploads pieces and falls back to blocks on failure. Content hashes cache
  each upload within the creator's namespace.
- Asset privacy: outer Roblox metadata uses only `Model`/`Image` display names
  and empty descriptions. Generated glTF asset metadata contains only
  `version: "2.0"` and uses generic `Mesh` node/mesh names. Persisted upload
  errors retain only safe status/category information, not raw provider bodies,
  operation error objects, or signed/full URLs.
- Evidence: terrain tests (`a_cube_meshes_to_a_closed_surface_facing_out`,
  `colliders_never_fill_caves_or_open_air`,
  `high_colliders_refine_rough_ground`), union tests
  (`cutouts_are_carved_through_nested_unions`, `keeps_part_meshes`), and the
  `real_map` ignored integration test.

### 4. Optimising, ordering and storing

- `rbx_map::optimize` drops hidden/untouchable parts and exact duplicates and
  merges lined-up lookalikes.
- `rbx_map::separate_faces` pushes overlapping coplanar faces apart to stop
  z-fighting.
- Numbers are rewritten as the shortest decimal of their f32 value
  (`storage::compact_numbers`), since Roblox stores them as f32 anyway.
- Rows are stable-sorted by distance to their **oriented box** from the map
  origin (`storage::order_near_origin`), so the spawn area loads first even for
  huge terrain pieces.
- `storage::finish` writes `map.rbxl`, `meta.json`, `groups.json`,
  `signs.json`, `preview.png`, and ready-made 500-row pages into a staging
  directory, then renames it into place.
- Evidence: `storage::tests::numbers_shrink_to_the_same_32_bit_floats`,
  `storage::tests::pages_start_near_the_origin`,
  `storage::tests::stored_pages_serve_like_before`,
  `preview::tests::draws_a_square_png_and_skips_invisible_rows`.

### 5. Serving the map

- `http::router` exposes `/v1/manifest`, `/v1/batch` and `/healthz`.
- Requests must pass `allow::only_allowed` (Roblox IP ranges by default; real
  IP read from a trusted proxy header) and carry `Authorization: Bearer
  <map token>`.
- `storage::page` serves single stored pages, joins up to four pages for newer
  scripts, handles mid-page resume, and enforces the loader invariants:
  `start == cursor`, `next == start + #items`, `done == (next == total)`, never
  an empty page, at most `MAX_BATCH` rows.
- Responses are gzip-compressed when accepted.
- Evidence: `http::allow::tests::middleware_filters_callers`,
  `storage::tests::stored_pages_serve_like_before` (including the HTTP/gzip
  path), and the `serve_check` example.

### 6. Generating and running the addon

- `lua_obfuscate::build_addon` fills `assets/HttpMapLoader.lua.in` with the
  public URL, map token and baked sign table, renames locals with scope
  analysis, minifies, and verifies its own output can be re-parsed.
- The in-game loader (`prepare`, `fetchPage`, `spawnRows` in the template)
  fetches the manifest, prefetches the next batch, builds parts under a
  20 ms/frame budget, styles/decorates them, creates groups and reference
  links, and reports progress to the host.
- Signs are built at addon startup because SCP:RP only reliably shows text
  created then; terrain and union meshes are Parts with `SpecialMesh`.
- Evidence: `lua_obfuscate::tests::addon_template_renames`,
  `rename::tests::keeps_globals_and_fields`, `minify` self-check, and the
  wire-protocol tests above.

## Validation evidence and limits

What the normal test suite proves:

| Claim | Code | Test / audit |
| --- | --- | --- |
| Binary and LZ4-compressed chunks read in order | `binary.rs`, `compress.rs` | `reads_plain_and_compressed_chunks_in_order` |
| Decompression can't balloon memory | `compress.rs` | `lz4_stops_at_the_declared_size`, `small_input_does_not_reserve_a_huge_claimed_size` |
| XML bombs/deep nesting are refused | `xml.rs` | `dtds_are_refused_in_any_case`, `overly_deep_trees_are_refused_before_parsing` |
| Lean/full rows round-trip | `storage.rs` | `lean_rows_leave_out_defaults_and_come_back_whole` |
| Page/batch/mid-page invariants | `storage.rs` | `stored_pages_serve_like_before` |
| Spawn-first ordering uses boxes | `storage.rs` | `pages_start_near_the_origin` |
| Preview PNG is valid and skips hidden rows | `preview.rs` | `draws_a_square_png_and_skips_invisible_rows` |
| Union carving stays inside cut-outs | `slab.rs`, `csg.rs` | `carving_never_cuts_away_more_than_its_cut_outs` |
| Terrain colliders never fill caves | `terrain.rs` | `colliders_never_fill_caves_or_open_air` |
| High-detail colliders refine rough ground | `terrain.rs` | `high_colliders_refine_rough_ground` |
| Addon local renaming is semantics-preserving | `lua-obfuscate` | `addon_template_renames`, rename scope tests |

The Rust suite covers the parser/converter, storage, HTTP protocol, asset
pipelines and addon generation; ignored tests need real maps or API credentials.
`cargo clippy --workspace --all-targets` is clean and CI runs clippy, the Rust
test suite, a release build, Linux desktop tests under Xvfb with the hash-pinned
`requirements-local-app-dev.txt`, and a separate Windows desktop test job using
the hash-pinned runtime requirements (`.github/workflows/ci.yml`).

What is *not* proven here:

- No live SCP:RP server or Roblox map is available in CI. Terrain meshes,
  colliders, union meshes, lights, signs and the newer loader changes were
  validated with synthetic tests/audits and, for many, on real maps during
  development; see the project documentation for those historical measurements.
- No sample `.rbxl`/reference JSON is committed, so `verify` and the ignored
  audits need your own files.
- Moderation behaviour for newly uploaded Roblox assets can only be observed
  in production.
- The project does not execute place scripts, so scripted map behaviour is not
  reproduced.

Reproduce the evidence:

```bash
cargo test --workspace
cargo clippy --workspace --all-targets
cargo build --release -p bot
# with your own map:
cargo run -p rbx-map --bin verify -- <map.rbxl> <reference-map.json>
cargo run -p rbx-map --example serve_check -- <map.rbxl>
```

## Workspace layout

```
crates/
  rbx-map/        .rbxl parser + geometry normaliser
  lua-obfuscate/  fills the addon template and minifies it (token-preserving,
                  self-validating)
  bot/            Discord bot + HTTP server + local headless modes
    src/
      config.rs   env/.env configuration
      local.rs    local-convert / local-serve lifecycle
      storage.rs  upload pipeline, on-disk map storage (pages) + indexes
      http/       axum server: /v1/manifest, /v1/batch
      commands/   /upload, /upload-url, /maps, /map-info, /script,
                  /rotate, /delete, /revoke, /help (one file each)
      main.rs     wires the HTTP server and Discord client together
    assets/HttpMapLoader.lua.in   the addon template (embedded at build time)
worker/            private Cloudflare Worker fetch proxy for /upload-url
local_app.py       Tkinter desktop workflow and tunnel/process lifecycle
```

## Prerequisites

Only Rust is needed for the Discord bot and the converter. The rest are for the
other components:

| Component | Needs |
| --- | --- |
| Discord bot + converter (`crates/`) | A recent stable Rust toolchain. A Discord application + bot token, and a public HTTPS URL that reaches the bot (see deployment below). |
| Local desktop app (`local_app.py`) | Rust (it builds and runs the `bot local-*` backend), Python 3.10+ with Tkinter, and the `tkinterdnd2` drag-and-drop package (the launchers install it into a private `.venv-local` from `requirements-local-app.txt`). Optionally `cloudflared` for a tunnel. See [LOCAL_APP.md](LOCAL_APP.md). |
| Worker (`worker/`) | Node.js LTS (`npm`/`npx`), only if you deploy the `/upload-url` fetch proxy. See [worker/README.md](worker/README.md). |
| Self-hosted node (Docker) | Docker Engine with the Compose plugin, `openssl` + `sha256sum`, a domain and a TLS-terminating reverse proxy. See [deploy/DOCKER.md](deploy/DOCKER.md). |

## Setup

```bash
cp .env.example .env      # then fill in DISCORD_TOKEN, PUBLIC_BASE_URL,
                          # HANDLER_ROLE_ID
cargo run --release -p bot
```

Use `--release`: converting a big map is several times slower without it.

On start the bot loads any previously stored maps, starts the HTTP server on
`HTTP_BIND`, connects to Discord, and registers its slash commands globally.

### Required and optional environment variables

`crates/bot/src/config.rs` reads two separate configurations: `Config::from_env`
(the Discord bot, returned by `cargo run -p bot`, `--check` included) and
`NodeConfig::from_env` (`bot node`, the self-hosted node). They share some
names but not the same required set. `.env.example` documents every variable
with its default.

| Variable | Discord bot (`bot`) | Node (`bot node`) | Notes |
| --- | --- | --- | --- |
| `DISCORD_TOKEN` | **required** | not read | Bot token from the Developer Portal. |
| `PUBLIC_BASE_URL` | **required** | **required** | Public HTTPS URL baked into addons; trailing slashes stripped. |
| `HANDLER_ROLE_ID` | **required** | not read | Fallback role allowed to use the commands (numeric id). |
| `DATA_DIR` | optional (`./data`) | **required** | Where maps are stored; node mode has no default. |
| `HTTP_BIND` | optional (`0.0.0.0:8080`) | **required** | Listen address. |
| `NODE_ADMIN_HASH` | not read | **required** | SHA-256 hex of the one-time setup code (64 chars), never the code itself. |
| `NODE_TOKEN_SECRET` | not read | **required** | Session-token HMAC key, at least 32 characters. |
| `ROBLOX_API_KEY` | optional | **required** | Open Cloud key. Optional for the bot (unions/terrain fall back to boxes/blocks); node-side conversion fails to start without it. |
| `ROBLOX_CREATOR_GROUP_ID` | optional | not read | Creator group for uploaded assets. |
| `HANDLER_ROLE_IDS` | optional | not read | Per-server handler roles (`guild:role,…`); overrides the fallback per guild. |
| `USER_MAX_MAPS`, `GUILD_MAX_MAPS`, `GUILD_STORAGE_MAX_MB`, `STORAGE_MAX_MB`, `MAX_MAPS`, `UPLOAD_QUEUE`, `UPLOAD_MAX_MB` | optional | `STORAGE_MAX_MB`, `MAX_MAPS` only | Discord-side quotas and caps; see the list under [Deployment](#deployment). The node has its own `NODE_STORAGE_MAX_MB` / `NODE_MAX_MAPS` and ignores the guild/user caps. |
| `UPLOAD_PROXY_URL`, `UPLOAD_PROXY_TOKEN` | optional | not read | Route `/upload-url` fetches through `worker/`. |
| `ALLOWED_IPS` | optional (`roblox`) | optional (`any`) | Note the different default: the bot is Roblox-only by default, the node accepts any caller. |
| `TRUSTED_PROXIES`, `CLIENT_IP_HEADER` | optional (`127.0.0.0/8,::1`, `CF-Connecting-IP`) | optional | Node mode rejects any `CLIENT_IP_HEADER` other than `x-forwarded-for`. |
| `TERRAIN_COLLIDERS`, `TERRAIN_PIECES`, `TERRAIN_TEXTURES`, `MESH_COLLISION`, `LIGHT_BOOST` | optional | not read | Converter tuning; see `.env.example`. |
| `NODE_*` (other than the two above) | not read | optional | TTLs, quotas and limits with their defaults, listed in `.env.example` and [deploy/DOCKER.md](deploy/DOCKER.md). |

Running the bot with `ROBLOX_API_KEY` unset is supported: linked unions then
load as boxes and terrain as blocks. Running `bot node` without it exits with
a config error.

## Testing

```bash
cargo test --workspace
cargo clippy --workspace --all-targets
cargo build --release -p bot
```

The desktop-app tests need `tkinterdnd2`, which a fresh clone does not have, so
create the venv first:

```bash
python3 -m venv .venv-local
.venv-local/bin/python -m pip install --disable-pip-version-check \
  --require-hashes --only-binary=:all: --no-cache-dir \
  -r requirements-local-app-dev.txt
.venv-local/bin/python -m unittest discover -s tests -p 'test_local_app.py' -v
```

The suite creates Tk windows, so never run it on your live display (`:0`). Use
the headless runner, which starts its own isolated Xvfb display:

```bash
PYTHON=.venv-local/bin/python tests/run_gui_headless.sh
```

It needs `Xvfb`, `xdpyinfo` and ImageMagick's `import`; `PYTHON` selects the
interpreter (the dev venv above has `tkinterdnd2` and Black).

A few integration tests are `#[ignore]`d because they need a real `.rbxl` or a
Roblox API key; see `CONTRIBUTING.md`. CI runs the normal Rust suite, clippy, a
release build, and Linux/Windows desktop test jobs. The Linux job uses the
hash-pinned development requirements; the Windows job uses the hash-pinned
runtime requirements.

## Discord app setup

1. Discord Developer Portal → New Application → Bot → copy the token into `.env`.
2. Invite the bot with the `applications.commands` scope (and `bot` scope). No
   privileged gateway intents are required — slash commands work without them.
3. Global commands can take a few minutes to appear the first time.

## Multiple servers

The slash commands are global, and every map is scoped to the server it was
uploaded in. A file uploaded in two servers becomes two maps with separate ids
and tokens, so neither server can read the other's pages.

Handlers are configured per server:

```ini
HANDLER_ROLE_ID=...                    # fallback role
HANDLER_ROLE_IDS=111111111111111111:222222222222222222,333333333333333333:444444444444444444
```

Server administrators can always use the commands. `/maps` only shows maps from
the current server; an admin sees all maps in that server but still cannot
manage another user's map. `GUILD_STORAGE_MAX_MB` and `GUILD_MAX_MAPS` bound each
server on top of the process-wide `STORAGE_MAX_MB` / `MAX_MAPS` caps.

## Deployment

The addon needs one public HTTPS URL, which you put in `PUBLIC_BASE_URL`. The bot
bakes that URL into each generated addon, so the same value covers local testing
and production.

**Local testing with cloudflared**

```bash
# terminal 1
cargo run --release -p bot             # listens on HTTP_BIND
# terminal 2
cloudflared tunnel --url http://localhost:8080
```

Copy the `https://<random>.trycloudflare.com` URL cloudflared prints into
`PUBLIC_BASE_URL`, restart the bot, and upload a map.

**Production (subdomain → VM)**

Point a subdomain (e.g. `maps.example.com`) at your VM and terminate TLS with a
reverse proxy (Caddy or nginx) in front of `HTTP_BIND`, or use a named
cloudflared tunnel. Set `PUBLIC_BASE_URL=https://maps.example.com`. Run the bot
under a process manager (systemd, etc.).

If you don't own a domain, `<public-ip>.sslip.io` resolves to the VM. Caddy can
get a Let's Encrypt certificate for it and proxy to `127.0.0.1:8080`:

```caddyfile
203.0.113.10.sslip.io {
    encode gzip
    reverse_proxy 127.0.0.1:8080
}
```

Set `PUBLIC_BASE_URL=https://203.0.113.10.sslip.io`,
`HTTP_BIND=127.0.0.1:8080`, `TRUSTED_PROXIES=127.0.0.0/8,::1`, and
`CLIENT_IP_HEADER=X-Forwarded-For` (Caddy sets it).

**`sslip.io` hostnames encode the public IP**, and that hostname is baked into
every generated addon. Use a domain (or a provider hostname) if you don't want
the IP in the script. A plain domain still resolves to the IP; only a proxy or
tunnel such as Cloudflare Tunnel hides the origin address.

**IP allowlist**

The HTTP API only answers Roblox game servers by default; everyone else gets
`403`. `/healthz` is also reachable from loopback (the host or a local proxy)
so the service can be checked without opening it up. Rejections are logged as
`rejected HTTP request from <ip>`. Configure with:

- `ALLOWED_IPS` — comma-separated ranges; `roblox` (default) expands to Roblox's
  published AS22697 ranges, `any` disables the check. E.g.
  `roblox,203.0.113.7`. Roblox custom servers may egress outside AS22697; if the
  bot log shows `/v1/... -> 403`, add the observed client IP or use `any` (the
  endpoints still require the map bearer token and are rate-limited).
- `TRUSTED_PROXIES` (default `127.0.0.0/8,::1`) and `CLIENT_IP_HEADER` (default
  `CF-Connecting-IP`) — behind a proxy the caller's IP is read from that header,
  but only on connections from a trusted proxy. With nginx/Caddy set
  `CLIENT_IP_HEADER=X-Real-IP` and have the proxy overwrite it.
- `HTTP_MAX_INFLIGHT` (default `8`, `0` disables) — requests served at once per
  map. A game server only needs one or two; extra requests get `429` with
  `Retry-After: 1` instead of piling up.
- `RATE_LIMIT_PER_MIN` (default `120`, `0` disables) — requests per caller IP
  per minute, as a token bucket so a burst of page fetches still works. Over
  the limit gets `429` with `Retry-After: 1`. The local server uses the same
  default.
- `ROBLOX_CREATOR_GROUP_ID` (optional) — positive Roblox group ID used as the
  creator for uploaded assets. The API key must be allowed to create assets for
  the group. When unset, the key owner's user ID is introspected. Asset caches
  are namespaced by creator, so changing it intentionally starts separate
  uploads. Uploaded `displayName` is only `Model` or `Image`, with an empty
  description and no map/project/user-derived metadata. Roblox still publicly
  shows the creator; a dedicated automation group can reduce ownership linkage,
  but asset bytes/geometry and IDs remain linkable.
- `STORAGE_MAX_MB` (default `8192`, `0` disables) — largest total size of
  stored maps. A new map that would exceed it is rejected before it is added;
  `/maps` shows current usage.
- `MAX_MAPS` (default `0` = unlimited) — most maps kept at once. Revoking a map
  frees both its slot and its bytes.
- `GUILD_STORAGE_MAX_MB` (default `2048`, `0` disables) and `GUILD_MAX_MAPS`
  (default `50`, `0` disables) — per-server quotas on top of the process-wide
  caps. A server cannot fill the disk on its own; `/maps` shows its usage.
- `USER_MAX_MAPS` (default `0` = unlimited) — most maps one user may keep in a
  server. Counted per user and server; revoking a map frees its slot.
- `UPLOAD_QUEUE` (default `8`, `0` means unlimited) — uploads allowed to wait
  for the single conversion slot. Waiting uploads show their position; extras
  are refused instead of piling up.

Every request is logged to `bot.log` (`HTTP GET /v1/batch?... -> 200 (3.2 ms)`),
except successful `/healthz` checks. If either the HTTP server or the Discord
client stops, the process exits so `run-bot.sh` / systemd restarts both. A port
that can't be bound stops it at start-up rather than leaving a half-working
bot.

## Commands

Commands work only in servers (not DMs) and only for members with the handler
role (`HANDLER_ROLE_ID`, or a per-guild entry in `HANDLER_ROLE_IDS`) or server
administrators. Replies are public.

Every map belongs to the **Discord server and user** that uploaded it. Maps are
invisible in other servers; uploading the same file in two servers creates two
ids and two tokens. `/map-info`, `/script`, `/rotate`, `/delete` and `/revoke`
only work for that owner in that server; `/maps` lists the caller's maps
(server admins see all maps in their server for moderation, but cannot manage
another user's map). Maps stored before multi-server/ownership support
(`guild_id == 0`) are admin-only; there is no implicit claim.

- `/upload file:<.rbxl>` — convert + store a map, get its loader addon
  (`.rbxlx`, `.rbxm` and `.rbxmx` work too; XML files are many times bigger
  than `.rbxl`, so big ones may not fit Discord's or `UPLOAD_MAX_MB`'s limit). The
  addon file contains the map's bearer token and is posted in the channel, so
  use a channel only handlers can read.
- `/upload-url url:<link>` — same as `/upload`, but the bot downloads the map
  from a link, so it isn't bound by Discord's attachment limit (capped by
  `UPLOAD_MAX_MB`, default 100). Google Drive and Dropbox share links are
  turned into direct downloads automatically. Configure the private Worker in
  `worker/` to hide the bot's origin IP from arbitrary link hosts and redirects.
  Without it, links resolving to private/local addresses are refused; the Worker
  rejects private-looking literals/hostnames but cannot verify DNS answers.
- Both upload commands take an optional `root:<path>` (e.g.
  `Workspace/Map`) when a file holds several maps: that root is imported as a
  map of its own, with its own id. Without it the bot picks the usual root.
- Both upload commands leave sign text out of the generated addon by default,
  which keeps it short enough to paste for maps with many signs; the signs
  still load with the map, with their labels hidden. Pass `signs:True` to bake
  the text in. The legacy `no-signs:True` is still accepted and wins when both
  flags are supplied. Uploading the same file again (with or without the flag)
  rebuilds the addon for the stored map, so there's no need to `/revoke` to
  switch; the stored map and its sign data are retained.
- The reply summarises the map (parts, pages, script size, signs, terrain,
  notes/warnings) and attaches a top-down `Map_<id>.png` preview next to the
  addon.
- While a map uploads, its message shows what the bot is doing (reading the
  map, getting unions, uploading meshes and terrain with counts, saving) and
  how long it has taken, then becomes the result. Discord only lets that
  message change for 15 minutes; a longer upload carries on in a message of
  its own in the channel.
- `/maps` — list your stored maps (id, name, part count) and storage usage.
- `/map-info id:<id>` — parts, pages, signs, meshes, lights, groups, stored
  size, creation time, converter version and notes, for a map you own. The
  token is never shown.
- `/script id:<id> [signs:True]` — rebuild and attach the loader addon for a
  map you own, using its current token. Pass `signs:True` to include text;
  legacy `no-signs:True` still removes it.
- `/revoke id:<id>` — delete a map you own and invalidate its token.
- `/delete id:<id>` — the same operation under the clearer name.
- `/rotate id:<id> [signs:True]` — keep a map you own but replace its
  token; the old script stops working and the reply attaches a new addon with
  the new token. Supports `signs` and legacy `no-signs` like `/upload`.
- `/help` — list these commands (ephemeral reply).

## In-game usage

Create one server addon, paste the whole `.lua` file the bot gave you, and
click **ADD ADDON** (not Run Once). The official SCP:RP API exposes commands
through the addon-commands panel. As the host, open `:addoncommands`; the
loader registers ten buttons:

| Button | What it does |
| --- | --- |
| **Map: load/resume** | Start the map or resume a stopped load. Also accepts a typed action: `/command map status`, `stop`, `clear`, `goto <id>`, `here`, `original`, `debug`, `diagnose`, `ungroup`. |
| **Map: status** | Load progress as a percentage (0–100); 0 when no map is loaded. |
| **Map: stop** | Stop the current load; progress is kept for a resume. |
| **Map: clear** | Remove the loaded map from the game. |
| **Map: go to map** | Teleport to a map by id — supply the id shown in the app's **Maps** tab. With no id it falls back to the loaded map's current placement. No other button needs an argument. |
| **Map: place here** | Set the next load's origin to the host's position. |
| **Map: original position** | Restore the authored origin before the next load. |
| **Map: debug** | Raw load counters in the Server Addons error window. |
| **Map: diagnose** | Report `http`, `jsonDecode` and `task.spawn` plus a `/v1/manifest` probe in the error log. |
| **Map: ungroup** | Flatten the import after it has loaded. |

Whether a real host shows all ten registrations is unverified — a host may
keep only one command or overwrite earlier ones. The original **Map:
load/resume** button still accepts the typed actions above, and the older
`!map...` chat commands remain for hosts that provide the undocumented
`chatted` event:

- `!mapload` — load (or resume) the map.
- `!mapstop` — pause. `!mapclear` — remove imported parts. `!mapstatus` — show progress.
- `!mapungroup` — flatten the import: move every part out of its Model/Folder
  and remove the groups.
- `!maphere` / `!maporiginal` — set/reset origin. `!mapgoto <id>` — teleport
  to the map with that id; without an id it teleports to the loaded map's
  current placement (the `!maphere` target if one was set).
- `!mapdebug` — show load details (parts loaded, stage, request/retry state,
  lights made/failed, signs built/failed, parts failed and cause flags) in the
  Server Addons error window. Numbers are spelled with letters, `a` = 0 …
  `j` = 9 (so `cea` = 240), because that window's filter blanks messages with
  numbers in them.

`/command map debug` and the **Map: debug** button intentionally throw an
error to print those stats; seeing `"error" called (parts a of a ...)` in the
log is normal and does not load anything. Use **Map: load/resume** to start a
load and **Map: status** (or `/command map status`) for progress.

`/command map diagnose` and the **Map: diagnose** button report whether
`http`, `jsonDecode` and `task.spawn` exist and test `/v1/manifest`; they
intentionally throw the result into the Server Addons log. Use them when the
bot log shows no HTTP requests.

The addon is silent apart from load progress, shown to the host as a bare
percentage in steps of 5 (`0` … `100`; no `%` sign, which the chat filter tags).
In normal operation it prints nothing and shows no errors (the debug and
diagnose controls deliberately throw their reports); if a load stalls, use
**Map: status** to see where it stopped, then **Map: load/resume** to resume.

### What gets imported

- What gets imported: all of `Workspace`, including what's beside a `Map`
  folder (maps often keep buildings and props there). The exception is a place
  saved from an SCP:RP server, which has its builds in `F3XBuilt` and an empty
  `Map`: if `F3XBuilt` has parts and `Map` has none, just `F3XBuilt`.
  Character models (anything with a Humanoid) come in as static figures.
- Parts load into the same Model/Folder structure they had in the original map.
- Meshes, decals/textures, lights, and SurfaceGuis on parts (text, images and
  frames, e.g. signs). BillboardGuis are not imported.
- Lights keep their colour, shadows and (spot lights) angle and face, and are
  fitted to SCP:RP's lighting from the map's own (which isn't imported: the
  server's stays as it is): a dark map's lamps (made to be the only light)
  get more Brightness and Range, by how dark the map was, up to 4 times as
  bright for a pitch-dark one like ACF. `LIGHT_BOOST` scales that (0 turns
  it off).
- Custom materials (MaterialVariants) can't be made in SCP:RP. A part using
  one gets its colour map tiled over every face instead (a mesh wears it as
  its texture); if the saved file doesn't include the custom material (often
  the case), the part gets its plain colour rather than the base material's
  look (`material_variant_textured` / `material_variant` in the upload notes).
  A part without a custom material of its own gets the one the map's
  MaterialService draws its material with, if any (`material_service_textured`),
  and so does terrain (see below).
- Double-sided meshes: MeshParts load as SpecialMeshes, which only show each
  triangle's front, so a `DoubleSided` mesh (often a thin wall) would vanish
  from behind. With a Roblox API key allowed to write assets, the bot uploads
  a copy of each such mesh with its triangles also facing back and uses that
  instead (`double_sided_fixed` in the upload notes; each mesh is uploaded
  once, then remembered). Meshes over 10,000 triangles, or in formats it
  can't read (text 1.x, 6.00/7.00), stay one-sided.
- Sign text: text set on a SurfaceGui label after startup can show as "Label",
  so baked text is set while the addon starts. Generated addons leave sign
  text out by default: the sign parts and GUIs still load, with their labels
  hidden. Opt in with `signs:True` on the Discord commands or `signs=1` on the
  node API; legacy `no-signs:True` / `remove_text=1` are still accepted and win
  when both are supplied. Rebuilding with either choice uses the stored sign
  rows, so the map and its sign data are retained. A no-text addon cannot
  recreate the labels later in the same session; regenerate or re-enable an
  addon built with text if they are needed. `!mapclear` removes the signs too.
- Unions: a saved map only links to a union's real shape on Roblox's servers.
  With a Roblox API key (bot `.env`, or the desktop app's advanced
  key option for local conversion), the bot
  downloads each union
  once and rebuilds it from its original parts, with their own shapes, colors
  and materials (`union_rebuilt` in the upload notes). Older places keep some
  unions' parts in the map itself; those are rebuilt without a key. Cut-outs
  (negated parts) are carved out using blocks and wedges: box cut-outs lined
  up with a block exactly, whether or not they go through (doorways, windows,
  recesses, notches), angled or round ones where they go straight through a
  flat block or wedge (bevelled table tops, arches), and cylinders hollowed
  or halved along their length (pipes, tunnel roofs) as a ring of boxes.
  With a Roblox API key allowed to write assets, such cylinders under 6
  studs across (or not collidable), which nobody walks through, instead
  load as one part wearing the carved shape as an uploaded mesh, keeping
  their own collision (`carved_meshes`). Each shape is uploaded once, then
  remembered.
  Other cut-outs, and any that would need more than 24 pieces for one part,
  stay filled. Unions
  that can't be downloaded, or every union without a key, load as solid boxes
  (`union_box`). Intersect unions load as their own box (`intersect_box`),
  which is exact when their parts are lined-up blocks. Loose NegateOperations
  are skipped (`negate_skipped`).
- Small unions as meshes: with a Roblox API key allowed to write assets, a
  union under 8 studs on its longest side loads as one part wearing its
  real shape (Roblox keeps it in the union's asset), uploaded once, instead
  of the parts it was made of (`union_meshes`). One that fills less than
  90% of its box (an arch, a frame, a railing) can't be touched, since
  SCP:RP would make it a solid box; the rest keep their collision. A union
  of several colours gets a small colour texture. Meshes show the part's
  colour but not its material's texture, which is why bigger unions (walls
  with doorways, stairs, big arches) stay as parts: they keep their
  collision and look. Old-style unions whose parts can't be downloaded load
  as their shape at any size instead of a box. If uploading fails, they
  load as parts (`meshes_as_parts`).
- Big meshes and unions collide as their shape, not their box: in SCP:RP a
  mesh is a part wearing it, which collides as its whole box, so a building,
  arch or tunnel made as one mesh (or a union left a box) would wall off
  everything inside its bounds. The place keeps the shape Roblox made each
  one collide as (convex pieces), so one at least 8 studs across two ways
  whose box would take much more room than that shape stops colliding and
  gets invisible boxes following the shape instead (`mesh_shape_colliders`,
  `union_shape_colliders`, `shape_collider_boxes`). Meshes set to collide
  as their box, small ones and mostly solid ones keep their box. Newer
  places store the shape in a way only partly worked out: there the pieces
  are estimated, leaving small gaps rather than invisible walls.
  `MESH_COLLISION=box` goes back to boxes.
- Terrain: SCP:RP addons can't edit terrain, so the map's terrain is rebuilt
  from parts, in a `Terrain` group. With a Roblox API key allowed to write
  assets, the bot turns its surface into meshes with the detail Roblox
  draws it at, one point per 4-stud voxel (thin terrain, like
  one-voxel tunnel walls, included), textured with Roblox's own texture
  of each material, tinted with the map's colours, or the texture of the
  custom material the map's MaterialService draws it with, as Studio does
  (`terrain_custom_materials` in the upload notes; no images uploaded;
  `TERRAIN_TEXTURES=painted` makes and uploads textures instead, with the
  ground painted in the map's colours and materials fading into each
  other), uploads them to the configured creator group (or the key owner's user
  account when no group is set; once per map and creator;
  can take a few minutes for big terrain) and adds invisible colliders to
  walk on (`terrain_meshes`, `terrain_colliders` in the upload notes): tilted
  plates where the ground allows (fully covered, walkable, solid underneath),
  on floors and on walls and cliffs (fitted to the drawn surface, so you
  don't float off or sink into it), and boxes that follow the voxels
  elsewhere (overhangs, edges, rough spots, caves, the
  terrain around underground rooms), so colliders never fill a cave or a room
  and every piece of ground can be stood on. That can mean tens of thousands
  of colliders for big, rough terrain; `TERRAIN_COLLIDERS=high` fits plates
  more tightly (0.4 studs, down to 4-stud squares) for rough ground at the
  cost of more parts, while `light` is the cheap, coarse opposite. Otherwise,
  or if uploading fails, the
  terrain comes as blocks in 4-stud steps (`terrain_blocks`). Only terrain
  touching the air is loaded: ground buried on all sides gets no blocks or
  collider boxes. Water is see-through and
  can be walked through. Places saved from an SCP:RP server (imported from
  `F3XBuilt`) skip terrain, since theirs is the game's own.
- Lighter maps: parts that are fully transparent and can't be touched (and
  hold no decals, lights or SurfaceGuis) are left out, as are exact copies,
  and identical blocks lined up face to face are merged into one
  (`hidden_removed`, `duplicates_removed`, `parts_merged` in the upload notes).
- Z-fighting: where two differently coloured parts have overlapping surfaces
  in the same plane (common in rebuilt unions, and in many maps as saved), the
  smaller part's surface is moved out by about a hundredth of a stud so it
  sits in front instead of flickering (`faces_separated` in the upload notes).
  Meshes and balls aren't adjusted.
- Maps uploaded before a feature was added don't gain it on their own:
  `/revoke` and re-upload them. Scripts made before an update keep working.

## Validating the converter

```bash
# byte-for-byte (at f32 precision) against a reference export
cargo run -p rbx-map --bin verify -- <map.rbxl> <reference-map.json>
# simulate the full HTTP pagination and assert the addon's invariants
cargo run -p rbx-map --example serve_check -- <map.rbxl>
```

No sample `.rbxl` or reference JSON is committed (they are large and often
third-party maps), so `verify` needs your own map + reference export. The
normal `cargo test --workspace` suite needs neither.

See `ARCHITECTURE.md` for how the pieces fit and the project documentation for
implementation status, limitations and optional next work.


## Contributing and security

Pull requests are welcome; start with [CONTRIBUTING.md](CONTRIBUTING.md). Do
not publish `.env`, logs, `DATA_DIR`, `target`, or a clone's `.git` history
without checking what they contain. See [SECURITY.md](SECURITY.md).

## License

MIT. See [LICENSE](LICENSE).

## Want to support our project?
-We cant upkeep our servers forever, in order to make sure you get everything safe and sound, donations are greatly appreciated at:
- BTC: `bc1q5jpctu3pueeaawel69r23r4dd90t5ew8n5swpe`
- ETH: `0x55ad184F238B6bFf7eFC5c552ACD783C6C3B877d`
- USDT: `0x55ad184F238B6bFf7eFC5c552ACD783C6C3B877d`
- XRP: `rE1RArRxeiGE461SgmTUPeAqPE26i9NFZY`
- SOL: `CakYFnwReiPjMs2ZthFRpdW3WZD2iyFSkaeMAU2Aq4iQ`
- TRON: `TL6ecSLtJgNRHxcsvYPjTP5XEerFHCYXQp`
- BNB: `0x55ad184F238B6bFf7eFC5c552ACD783C6C3B877d`
