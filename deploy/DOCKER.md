# Self-hosting the SCP:RP map node with Docker

This runs the headless `bot node` service: it serves maps over HTTP on port
`8080` and converts uploaded place files server-side. There is no Discord bot,
no tunnel and no TLS in the container — you put a reverse proxy in front.

> **WARNING — this node spends *your* Roblox credentials.** Server-side
> conversion (`/v1/import`) uses `ROBLOX_API_KEY` and uploads generated assets
> (terrain/union meshes). Node mode has no creator-group setting, so those
> assets are owned by the key's account and are visible on its public profile.
> **Use a dedicated Roblox alt account, never your main account.** Anyone you
> let use the node can cause uploads and moderation activity on that account.
> Treat the key like a password: scope it, rotate it if it leaks, and revoke it
> if you stop running the node.

## Requirements

- A host with Docker Engine and the Compose plugin (`docker compose version`).
- A domain name and an external TLS-terminating reverse proxy (nginx, Caddy,
  Traefik, Cloudflare Tunnel, etc.) pointing at `http://<host>:8080`.
- `openssl` and `sha256sum` (for generating secrets) on the machine where you
  prepare `.env`.

## 1. Clone the repository

```bash
git clone https://github.com/hello29384/scprp-map-importer.git
cd scprp-map-importer
```

## 2. Create `.env`

The image contains no configuration. Compose reads all settings from `.env`:

```bash
cp .env.example .env
chmod 600 .env
```

Edit `.env` so it contains at least the following. The example file is written
for the old Discord deployment, so ignore/leave empty `DISCORD_TOKEN`,
`HANDLER_ROLE_ID`, the terrain options, etc. — `bot node` does not read them.

```dotenv
# Public HTTPS URL baked into every generated addon (no trailing slash).
PUBLIC_BASE_URL=https://maps.example.com

# Absolute path inside the container; must match the named-volume mount.
DATA_DIR=/data

# Must match the published port and the healthcheck below.
HTTP_BIND=0.0.0.0:8080

# Fill in from section 3 and 4. Never commit these.
NODE_ADMIN_HASH=
NODE_TOKEN_SECRET=
ROBLOX_API_KEY=

# Optional (defaults shown). Uncomment to change.
# NODE_TOKEN_TTL_SECS=86400
# NODE_MAX_UPLOAD_MB=100
# NODE_USER_MAX_MAPS=5
# NODE_USER_MAX_MB=256
# NODE_MAX_CONVERT=1
# NODE_ASSET_CACHE_DIR=/data
# NODE_REVOKED_FILE=/data/node-revoked.txt
# ALLOWED_IPS=any
# TRUSTED_PROXIES=127.0.0.0/8,::1
# CLIENT_IP_HEADER=x-forwarded-for
```

Node mode accepts only `CLIENT_IP_HEADER=x-forwarded-for` and exits with a
config error for any other value, so leave it at the default and make your
reverse proxy set/overwrite `X-Forwarded-For` (the nginx and Caddy examples in
section 8 do).
The full list of node settings with code-accurate defaults is in
[`.env.example`](../.env.example).

`PUBLIC_BASE_URL`, `DATA_DIR`, `HTTP_BIND`, `NODE_ADMIN_HASH`,
`NODE_TOKEN_SECRET` and `ROBLOX_API_KEY` are **required**. If one is missing,
the binary exits with `config error: missing required environment variable ...`;
see section 7.

## 3. Generate `NODE_ADMIN_HASH` and `NODE_TOKEN_SECRET`

`NODE_ADMIN_HASH` is the SHA-256 hex digest of a one-time operator setup code.
The **code itself** is what you later hand to trusted admins (they POST it as
`{"code":"..."}` to `/v1/activate` to get a trusted-tier session); the server
stores only its hash. Hash the exact bytes with no trailing newline:

```bash
SETUP_CODE="$(openssl rand -hex 24)"
printf 'Setup code (save this privately): %s\n' "$SETUP_CODE"
printf '%s' "$SETUP_CODE" | sha256sum | cut -d' ' -f1   # paste into NODE_ADMIN_HASH
```

Store the setup code in your password manager. **Do not** put the raw code in
`.env` or in git; a lost code can simply be replaced by generating a new one
and updating the hash.

Session tokens are HMAC-signed with `NODE_TOKEN_SECRET`, which must be at least
32 characters:

```bash
openssl rand -base64 48   # paste into NODE_TOKEN_SECRET
```

Rotating `NODE_TOKEN_SECRET` invalidates every outstanding session (users
re-activate automatically); rotating `NODE_ADMIN_HASH` invalidates the old
setup code.

## 4. Obtain `ROBLOX_API_KEY`

1. Go to <https://create.roblox.com> → **Open Cloud** → **API Keys** while
   signed into your dedicated alt account.
2. Create a key restricted to that account's assets, with **Asset: Read** and
   **Asset: Write** permissions. Read-only is enough for union parts but leaves
   terrain as blocks; the node's server-side conversion needs write access to
   upload generated meshes.
3. Copy the key value into `ROBLOX_API_KEY` in `.env`. Never commit it, never
   paste it into the addon, and never give it to users — it stays on the node.

Remember the warning at the top: every conversion can create public assets on
this account. Keep it an alt, and budget for its quota/moderation risk.

## 5. Set the public URL and storage path

- `PUBLIC_BASE_URL` must be the **external HTTPS URL** that users reach through
  your reverse proxy, e.g. `https://maps.example.com`, with no trailing slash.
  It is compiled into every addon the node produces. Change it *before* users
  generate addons; if you change it later, regenerate/reinstall the addons.
- `DATA_DIR` must be `/data` (or another absolute container path). `compose.yml`
  mounts the named volume `node-data` at `${DATA_DIR:-/data}`. If you edit
  `DATA_DIR` in `.env`, Compose follows it automatically — keep it absolute and
  inside the container.
- `HTTP_BIND=0.0.0.0:8080` must keep matching the `"8080:8080"` port mapping
  and the healthcheck. The service binds all interfaces so the proxy (possibly
  on the Docker host) can reach it.

## 6. Start the node

```bash
docker compose up -d --build
```

The first build compiles Rust and can take a few minutes. Then:

```bash
docker compose ps
docker compose logs -f node
```

A healthy start logs `node mode: ...` and `node HTTP server listening on
0.0.0.0:8080`. If a required variable is missing, the process exits with its
config error and `restart: unless-stopped` keeps restarting it — fix `.env` and
run `docker compose up -d` again.

## 7. Verify health

From the Docker host:

```bash
curl -fsS http://127.0.0.1:8080/healthz
# ok
```

And check Compose's health status:

```bash
docker compose ps
# node  ...  (healthy)
```

The `/healthz` route always returns `ok` for a loopback caller even if you
restrict `ALLOWED_IPS`, so the container's own healthcheck keeps working.

## 8. Put a reverse proxy in front (TLS termination)

There is no Caddy or nginx container in `compose.yml` by design. Terminate TLS
on your own reverse proxy and point it at `http://127.0.0.1:8080`:

<details>
<summary>nginx example</summary>

```nginx
server {
    listen 443 ssl http2;
    server_name maps.example.com;
    # ssl_certificate / ssl_certificate_key ...;

    location / {
        proxy_pass http://127.0.0.1:8080;
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
    }
}
```

</details>

<details>
<summary>Caddy example (run Caddy yourself, outside this Compose file)</summary>

```caddyfile
maps.example.com {
    reverse_proxy 127.0.0.1:8080
}
```

</details>

Keep `localhost:8080` reachable from the proxy host, and set
`PUBLIC_BASE_URL` to the resulting `https://` URL.

By default `ALLOWED_IPS=any` disables the IP allowlist — every non-public route
still requires a map token or a signed session token. If you tighten
`ALLOWED_IPS` to Roblox's ranges or specific IPs, also set:

- `CLIENT_IP_HEADER` to the header your proxy actually overwrites (e.g.
  `x-real-ip` for the nginx snippet; Caddy uses `x-forwarded-for` by default).
- `TRUSTED_PROXIES` to the proxy's IP/CIDR (e.g. `127.0.0.0/8,::1` for a proxy
  on the same host).

Otherwise the node sees the proxy's IP as the caller and legitimate requests
get `403`. The header is trusted only from `TRUSTED_PROXIES`.

## 9. Revoke a session

If a session token is compromised, revoke it (or a `jti` prefix) through the
same binary:

```bash
docker compose exec node bot node-revoke <jti-prefix-or-session-token>
```

A prefix of at least 4 characters is enough and avoids pasting a whole token
into shell history. Revocations are written to `$DATA_DIR/node-revoked.txt`
(`/data/node-revoked.txt` by default, on the named volume) and are permanent
until you remove that file. Audit lines on stderr contain hashed subjects and
fixed reason labels only — no tokens, codes or payloads are logged.

## 10. Back up

The map data, addon cache and revocation list live in the `node-data` named
volume (actual name `<project>_node-data`; check `docker volume ls`). Pick one:

```bash
# Copy the live data directory out (simplest; stop the node first for a
# crash-consistent copy):
docker compose stop node
docker compose cp node:/data ./data-backup
docker compose start node

# Or archive the volume through a throwaway container (replace PROJECT with
# the Compose project name):
docker run --rm \
  -v PROJECT_node-data:/data \
  -v "$PWD:/backup" \
  debian:bookworm-slim \
  tar czf /backup/node-data.tgz -C /data .
```

Back up `.env` **separately and securely** — it holds the Roblox key, token
secret and admin hash. Keep both backups out of git. On a fresh volume, ship
the files as user `bot` (uid/gid created by the Dockerfile); Docker normally
copies `/data`'s ownership into a new named volume, but a restored volume with
root-owned files will make the non-root process fail to write.

## 11. Update / stop

```bash
git pull
docker compose up -d --build   # rebuilds the image from the new sources

docker compose down             # stop and remove the container (volume is kept)
docker compose down -v          # ALSO deletes the map data volume — destructive
```

## Connect the desktop app to your node

In the app, open **Settings → Nodes → Add** and give the node a name and its
base URL — for example `http://192.168.x.x:8080` for a node on your LAN, or your
HTTPS domain such as `https://maps.example.com`. Pick the node from the selector
in the header. The app auto-activates with a private install ID; you do not need
an operator code or a Roblox key in the app. The node the app ships with is
already listed and selected; add yours to replace it.

The app rejects public `http://` URLs unless the host is `localhost`/loopback,
so a LAN node needs either HTTPS (via your reverse proxy) or a localhost tunnel.
TLS termination is external: the container serves plain HTTP on port `8080`, as
described in section 8.

## Optional node settings

| Variable | Default | Meaning |
| --- | --- | --- |
| `NODE_TOKEN_TTL_SECS` | `86400` | Session token lifetime in seconds. |
| `NODE_MAX_UPLOAD_MB` | `100` | Max size of one uploaded place file. |
| `NODE_USER_MAX_MAPS` | `5` | Max maps per install (`0` disables). |
| `NODE_USER_MAX_MB` | `256` | Max stored bytes per install, in MiB (`0` disables). |
| `NODE_MAX_CONVERT` | `1` | Concurrent conversions; extras wait in the queue (and get `429` once it is full). |
| `NODE_ASSET_CACHE_DIR` | `DATA_DIR` | Persistent shared cache for downloaded unions and uploaded terrain assets. Must stay outside `DATA_DIR/.jobs`; job cleanup never touches it. |
| `NODE_REVOKED_FILE` | `DATA_DIR/node-revoked.txt` | Revocation list path. |
| `ALLOWED_IPS` | `any` | IP allowlist; `any` disables it (tokens still protect routes). |
| `TRUSTED_PROXIES` | `127.0.0.0/8,::1` | Networks whose client-IP header is believed. |
| `CLIENT_IP_HEADER` | `x-forwarded-for` | Header carrying the real client IP. Node mode rejects any other value. |
