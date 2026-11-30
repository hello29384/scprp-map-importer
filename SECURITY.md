# Security

## Reporting a vulnerability

Please do not open a public issue for a live vulnerability or leaked secret.
Reports go through GitHub private security advisories on this repository
(Security tab → "Report a vulnerability"). That channel is **not enabled yet**;
until it is, there is no private intake path and no address to send reports to.
Include:

- affected version/commit,
- a minimal reproduction or request,
- impact and any known exploitation,
- whether a secret/token may have leaked.

If a bot token, Roblox API key or map token leaked, revoke/rotate it first.
Deleting a message or commit is not enough.

## Secrets and private data

Keep these out of git and out of screenshots/archives:

- `.env` — Discord bot credentials/configuration (`DISCORD_TOKEN`,
  `ROBLOX_API_KEY`, `UPLOAD_PROXY_TOKEN`, `HANDLER_ROLE_ID`, deployment URL).
  The desktop app does not read this file or accept its Roblox key from the environment.
- `DATA_DIR/` — uploaded place files, generated pages, per-map bearer tokens,
  Roblox asset caches.
- `*.log` — request logs, rejected IPs, map ids and errors,
- `target/` — build artifacts containing local paths,
- `.venv-local/` — local Python environment for the desktop app,
- desktop `settings.json`, generated addons and short-lived OS-temporary tunnel
  token files.

`.gitignore` covers `/data`, `/local-data`, `/scprp-map-local` and
`/.scprp-local`. A custom desktop data folder also gets an enforced private
nested `.gitignore` (`*` and `!.gitignore`) and cannot be a Git repository root or
contain Git-tracked files. **Save .lua** refuses destinations inside any Git
worktree. Verify `git status`
and use `git archive`/a clean clone when publishing rather than zipping the
working directory.

## Deployment hardening

The defaults are intentionally conservative:

- The HTTP API accepts only Roblox's ranges (`ALLOWED_IPS=roblox`). Keep it
  that way unless you have a reason; `/healthz` additionally allows loopback
  for local monitoring.
- Behind a reverse proxy/cloudflared, only trust client-IP headers from
  `TRUSTED_PROXIES` and make the proxy overwrite them.
- Serve `/v1/*` over HTTPS. Map bearer tokens are embedded in generated addons
  and identify the map; treat an addon file as a secret.
- Use `/revoke` when a map should stop being served. Tokens are per map and
  random; re-uploading the same file keeps the same token unless revoked.
- `HTTP_MAX_INFLIGHT` is a per-map concurrency cap. `RATE_LIMIT_PER_MIN`
  (default `120`, `0` disables) is a per-caller-IP token bucket used by both the
  Discord bot and local server. Add network-level quotas for a public deployment.
- The bot only writes assets with the permissions of `ROBLOX_API_KEY`. Use a
  dedicated key with the minimum permissions (Legacy Asset for union downloads;
  Assets write only if you want terrain/union meshes and double-sided copies).
  Set `ROBLOX_CREATOR_GROUP_ID` to upload under a dedicated Roblox group; when
  unset, the key owner's user ID is introspected. Asset caches are namespaced by
  creator, so changing creators intentionally creates separate uploads.
- Uploaded asset `displayName` is only `Model` or `Image` and `description` is
  empty. No map/project/filename/user-derived metadata is sent. Generated glTF
  files likewise contain only `asset.version: "2.0"` for asset metadata and use
  the generic node/mesh name `Mesh`; no generator or project string is embedded.
  Roblox still publicly displays the creator; a dedicated automation group can
  reduce direct ownership linkage, but the group's own owner/membership can still
  be public and asset bytes/geometry and asset IDs remain linkable. Meshes that
  remain linked to original Roblox asset IDs can still reveal their original
  creators; only assets uploaded by this tool receive the generic metadata.
- Persisted Roblox network/upload errors retain only a safe status or failure
  category. Raw response bodies, operation error objects, and signed/full
  request URLs are not copied into warnings or logs.
- `/upload-url` refuses private/link-local addresses and non-public DNS
  resolutions in direct mode. With `UPLOAD_PROXY_URL` and `UPLOAD_PROXY_TOKEN`,
  the target and every redirect are fetched by a private Cloudflare Worker
  instead, so link loggers see Cloudflare egress rather than the bot's IP. The
  Worker rejects private-looking literals/hostnames but cannot inspect DNS
  answers; direct mode is the only path with resolver-level filtering. The proxy
  streams responses, strips tracking headers, validates each hop, fails closed
  and never executes page JavaScript. Some file hosts may block Cloudflare
  egress; test your sources before relying on it.
- Persisted download errors contain only safe status/failure categories, never
  full URLs, signed query strings or proxy credentials.
- Uploads are untrusted: the parser caps chunk sizes and decompressed output
  and refuses pathological XML nesting. Report any bypass.

## Local desktop app

The local app does not weaken the map API's authentication:

- The Rust server binds loopback only and rejects `0.0.0.0`/public addresses.
- It binds before any tunnel starts, preventing a busy port from exposing an
  unrelated local service.
- Only the selected map is loaded, even when older maps exist in the data folder.
- `/v1/manifest` and `/v1/batch` still require the selected map's random bearer
  token and default to 120 requests/minute per caller IP. `/healthz` is public
  through the tunnel.
- The Roblox API key is held in GUI memory and sent once over stdin to
  `bot local-convert --api-key-stdin`. It never appears in arguments,
  environments, `settings.json`, logs, or the addon. Its GUI references are
  dropped after use, and output is redacted if a child echoes it.
- A named Cloudflare tunnel token is held in GUI memory and written to a
  private file inside an OS-temporary directory, not the data folder. POSIX
  directory/file modes are `0700`/`0600`; Windows removes inherited permissions
  and grants only the current user via `icacls`.
  `cloudflared tunnel --no-autoupdate --loglevel info run --token-file <path>`
  reads it; the directory is deleted after registration, failure or shutdown.
  After a hard crash, only app-prefixed directories in OS temporary storage with
  a current-user owner marker and an age over one hour are cleaned on the next
  start. The token never appears in arguments, environments, `settings.json`,
  logs, or the addon and is redacted if a child echoes it. Named tunnels
  preflight `cloudflared --version` and require 2025.4.0 or newer.
- Converter, server and tunnel child environments strip every `TUNNEL_*`,
  `CLOUDFLARE_*` and `CF_*` variable (case-insensitively), plus
  `ROBLOX_API_KEY`, `DISCORD_TOKEN`, `DUCKDNS_TOKEN`, `SECRET_ID` and
  `SESSION_TOKEN_ID`. Launchers scrub known
  credentials before build/install; the Unix launcher removes all three
  prefixes and sets `umask 077`.
- Tunnel processes run with `--loglevel info` and an explicit empty config
  (`/dev/null`, or `NUL` on Windows), so cloudflared cannot pick up an ambient
  config file, token, trace output or metrics listener. Inherited `TUNNEL_*`
  logfile, log-directory and debug settings are removed with the rest of the
  prefix.
- Event redaction recursively covers string keys and values in nested dicts,
  lists and tuples. Shutdown stops the children and joins output-reader threads;
  secret sentinel references are dropped only after every reader exits, so
  buffered output and shutdown echoes are redacted.
- On Unix, data/settings directories are `0700` and files, including addons, are
  `0600`. On Windows, the current user is granted full control of the
  data/settings/addon paths via `icacls`; entries inherited from the parent
  folder are kept, so privacy there depends on the parent (normally the user's
  profile). The Python runtime dependency is hash-pinned and installed with
  `--require-hashes --only-binary=:all: --no-cache-dir`.
- Local conversion stdout returns map metadata, not the map bearer token. The
  token stays in private map metadata and the final addon.
- The addon contains the public URL, map token and signs. Anyone with the script
  can download that map; use a fresh data folder/script if it leaks.
- Cloudflare quick tunnels hide the origin address but are temporary. DuckDNS
  alone does not provide TLS or port forwarding; use a TLS reverse proxy.
  Cloudflare MCP confirmed the named tunnel currently has no ingress config or
  assigned public hostname; DuckDNS still points to the VPS, so named-tunnel
  ingress remains unverified.
- Stop/window-close/SIGTERM cleanup terminates the server before the tunnel and
  converter. Do not use `SIGKILL` as the normal shutdown path.

See [LOCAL_APP.md](LOCAL_APP.md) for setup and operational details.

## Supported versions

Only the current `main` is supported. Security fixes will target it; there are
no long-lived release branches yet.
