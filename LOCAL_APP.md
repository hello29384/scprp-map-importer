# Local desktop app

The local app is the simplest way to import a map without running the Discord
bot or a VPS. It is local-first: no app account and no centralized backend. In
local mode no map or key is sent anywhere except Roblox asset APIs and the tunnel
provider. The default provider is a node, which converts on its operator's server
and therefore does receive your place file — see
[Where the map is converted](#where-the-map-is-converted).

## Quick start

### Linux / macOS

Prerequisites:

- Rust toolchain (`cargo`)
- Python 3.10 or newer with Tkinter
- `cloudflared` for the default Cloudflare tunnel (optional if you configure a
  public URL yourself); named tunnels require **cloudflared 2025.4.0+** for
  `--token-file`

```bash
./run-local-app.sh
```

The launcher builds the Rust backend, creates a private `.venv-local`, installs
the hash-pinned drag-and-drop helper with `--require-hashes`,
`--only-binary=:all:` and `--no-cache-dir`, and opens the dark-themed window. On
Unix it sets `umask 077`; before building or installing anything, both
launchers remove known credential variables from the environment. The Unix
launcher also removes every `TUNNEL_*`, `CLOUDFLARE_*` and `CF_*` variable; the
Windows launcher clears the known names listed in [SECURITY.md](SECURITY.md).

Install `cloudflared` using Cloudflare's official instructions:
<https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/downloads/>

### Windows

Prerequisites:

- Rust toolchain (`cargo`)
- Python 3.10 or newer with Tcl/Tk
- `cloudflared` for the default Cloudflare tunnel (optional for manual URLs);
  named tunnels require **cloudflared 2025.4.0+** for `--token-file`

Double-click `run-local-app.bat`, or run it from PowerShell. It performs the
same local setup and launches the app.

## Use it

1. Drop one `.rbxl`, `.rbxlx`, `.rbxm` or `.rbxmx` file onto the window (or
   click the drop area).
2. Conversion starts automatically. Progress and errors appear in the status
   line and **Log** tab.
3. When ready, the complete addon script appears in **Addon script**.
4. Click **Copy script** and paste it into an SCP:RP server addon. Use
   **ADD ADDON**, not **Run Once**.
5. In game, open `:addoncommands` and press **Map: load/resume**; each other
   action has its own button (**status**, **stop**, **clear**, **go to map**,
   **place here**, **original position**, **debug**, **diagnose**,
   **ungroup**). Whether a real host shows all ten registrations is unverified.
6. Keep the app and tunnel online until the map finishes loading. **Stop**
   shuts down the server and tunnel cleanly.

The app writes a convenience copy under:

```text
<data folder>/addons/<map-name>-scprp.lua
```

**Save .lua** lets you choose another location, but refuses destinations inside
any Git worktree because the script contains a map bearer token.

## Where the map is converted

The default provider is a node, and **converting through a node uploads the
place file to that node's operator**, who converts it on their server. The
Roblox API key that conversion uses lives on that server; your machine holds
none. Local conversion (the three tunnel providers) does not upload the place
file: only the assets the map refers to are fetched from or uploaded to Roblox,
and only if you opt in to your own key.

## Settings

Open **Settings** only if you want to change something. The app ships with a
node already selected, so the first map converts without touching Settings;
every field is optional.

- **Map root** — import one instance such as `Workspace/Map`. Blank auto-detects
  the map root.
- **Roblox API key** — an **advanced opt-in**, off by default, and only offered
  for local providers. The field appears after you tick **Use my own Roblox API
  key for local conversion (advanced)**; with the default node provider there
  is no field at all, because the node uses its own key. When used, the key is
  held in GUI memory only, the app sends it once over stdin to
  `bot local-convert --api-key-stdin`, then drops its GUI references. It is
  never written to `settings.json`, command-line arguments, child environments,
  logs, or the addon. Switching back to the node clears the field. Re-enter it
  after restarting the app.
- **Roblox creator group ID** — optional positive group ID. Generated assets are
  uploaded under that group instead of the API key owner's user account. Use a
  dedicated automation group if ownership linkage matters.
- **Tunnel** — the default **SCP:RP Node** (a hosted node, already
  selected), Cloudflare quick tunnel, Cloudflare named tunnel, or a manually
  managed public URL.
- **Public URL / hostname** — full `https://...` address for named-tunnel or
  manual/DuckDNS mode.
- **Tunnel token** — named tunnels only. Paste the connector token from the
  Cloudflare dashboard. It is held in GUI memory, written to a private OS
  temporary directory for `cloudflared --token-file`, and deleted after
  registration or failure. It is not stored in the data folder. The token never
  enters arguments, child environments, `settings.json`, logs, or the addon.
- **cloudflared** — auto-detected from `PATH` or beside the app; use **Browse**
  if it is installed elsewhere.
- **Local port** — `0` chooses a free loopback port automatically for quick
  tunnels. Named-tunnel and manual public URL modes need the fixed port used by
  the Cloudflare ingress rule or your proxy/forwarder.
- **Data folder** — converted maps, asset caches, and convenience addon copies.
  Non-secret settings are stored separately in the default per-user data
  location. Custom data folders are kept private and get a nested `.gitignore`;
  they cannot be Git repository roots.

### Roblox API key

The key is optional and advanced. The default provider is a node, which converts
on the operator's server with **the operator's** key, so the app shows no key
field for it and your machine holds nothing. To convert locally instead, pick a
local provider (Cloudflare quick tunnel, Cloudflare named tunnel, or Public
URL / DuckDNS); then the checkbox **Use my own Roblox API key for local
conversion (advanced)** appears. The key field appears only once that checkbox
is on. Leave it off and local conversion still works — unions stay boxes and
terrain stays blocks (see [docs/LIMITATIONS.md](docs/LIMITATIONS.md)).

A key shorter than 8 characters is refused when you click **Save**, because the
log redaction cannot hide it reliably. Paste the full key.

Create a key at:

<https://create.roblox.com/dashboard/credentials?activeTab=ApiKeysTab>

Enable the **Assets** API:

- **Read** (`asset:read`) — download union source parts.
- **Write** (`asset:write`) — upload generated terrain/union meshes and
  double-sided copies.

Without a key, the importer still works, but linked unions remain boxes,
terrain uses block fallbacks, and some mesh upgrades are unavailable. With a key
that can write assets, uploads use the **Roblox creator group ID** when set;
otherwise the app introspects the key owner's user ID as before. Asset caches
are namespaced by creator, so changing the creator causes separate uploads.

Uploaded assets have only the generic display names `Model` or `Image` and an
empty description; map, project, filename and user-derived labels are not sent.
Generated glTF files likewise carry only `asset.version: "2.0"` and generic
node/mesh names `Mesh`, with no generator/project string. Roblox still publicly
displays the creator, so only a dedicated automation group can reduce direct
ownership linkage. The group's own owner/membership can still be public, and
asset bytes/geometry and asset IDs remain linkable. Network/upload failures
retain only safe status/category information, not raw response bodies,
operation error objects, or signed/full request URLs.

## Cloudflare quick tunnel

The app starts the loopback map server first, then runs:

```bash
cloudflared tunnel --config /dev/null --no-autoupdate --loglevel info \
  --url http://127.0.0.1:<chosen-port>
```

Cloudflare assigns a free HTTPS `*.trycloudflare.com` address. The app bakes
that address and the map's random bearer token into the generated script.

Quick-tunnel addresses change whenever the tunnel restarts. The app generates
a fresh script each run, so replace the old addon after restarting. For a
stable hostname, use a named Cloudflare tunnel or the manual public URL mode.

## Cloudflare named tunnel

Use this when you already have a remotely managed tunnel in Cloudflare:

1. Install **cloudflared 2025.4.0 or newer** — needed only for the Cloudflare
   tunnel modes, not for the default node. Before starting a named tunnel,
   the app runs `cloudflared --version` and refuses an older or unreadable
   version; `--token-file` is required by the app's credential handling.
2. In the Cloudflare Zero Trust dashboard, open **Networks → Tunnels** and copy
   the tunnel's connector token.
3. Configure the tunnel's public hostname and ingress service, for example
   `https://maps.example` → `http://127.0.0.1:8787`.
4. In the app's Settings choose **Cloudflare named tunnel**, enter the public
   `https://...` URL, set the same fixed local port (`8787` in this example), and
   paste the connector token.
5. Drop a map. The app creates a private directory in the operating system's
   temporary storage, writes the token to a private file, and runs:

   ```bash
   cloudflared tunnel --config /dev/null --no-autoupdate --loglevel info run \
     --token-file <private-temp-path>
   ```

   On POSIX, the directory/file modes are `0700`/`0600`. On Windows, `icacls`
   removes inherited access and grants only the current user. The app waits for
   **Registered tunnel connection**, deletes the temporary directory/token
   file, then writes the addon with your stable hostname. The directory is also
   deleted on failure or shutdown. After a hard crash, the next named-tunnel
   start removes only app-prefixed token directories in OS temporary storage
   that belong to the current user and are older than one hour.

The tunnel name/UUID is not needed when using a connector token. The token is
not saved, so re-enter it after restarting. Anyone with the token can run the
tunnel; rotate it if it leaks.

Current deployment status: Cloudflare MCP confirmed that the named tunnel has
no ingress configuration and no assigned public hostname. DuckDNS still points
to the VPS, so named-tunnel ingress remains unverified.

## DuckDNS / manual public URL

DuckDNS provides DNS, **not** a tunnel or TLS certificate. For this mode you
must:

1. Point your DuckDNS hostname at the machine running a public TLS reverse
   proxy.
2. Forward public HTTPS (normally port 443) to that proxy.
3. Proxy to the app's fixed loopback port, for example:

   ```caddyfile
   your-name.duckdns.org {
       encode gzip
       reverse_proxy 127.0.0.1:8787
   }
   ```

4. In Settings choose **Public URL / DuckDNS**, set the local port to `8787`,
   and enter `https://your-name.duckdns.org`.

The Rust server itself always binds to loopback and speaks HTTP; TLS is
terminated by your proxy. Do not forward directly to the app from the public
internet.

## Security properties

- The HTTP server binds only to `127.0.0.1` (or `::1`) and refuses public binds.
- It binds before a tunnel starts, so a busy port cannot briefly expose an
  unrelated local service.
- `/v1/manifest` and `/v1/batch` require the map's random 128-bit bearer token.
  The local API defaults to **120 requests/minute per caller IP** (token bucket;
  excess requests get `429` with `Retry-After: 1`).
- Only the selected map is loaded into the local server, even if the data folder
  contains older maps.
- The Roblox API key is sent once over stdin to the converter child. It never
  appears in arguments, environments, `settings.json`, logs, or the addon. GUI
  references are dropped after use, and output is redacted if a child echoes it.
- A named Cloudflare tunnel token is passed through a private `--token-file` in
  OS temporary storage, never through arguments, environments, `settings.json`,
  logs, the data folder, or the addon. POSIX directory/file modes are
  `0700`/`0600`; Windows uses a current-user-only DACL applied with `icacls`.
  The directory is removed after registration, failure or shutdown; stale
  current-user directories older than one hour are cleaned on the next start.
  Named tunnels preflight cloudflared and require version 2025.4.0 or newer.
- Converter, server and tunnel child environments strip every `TUNNEL_*`,
  `CLOUDFLARE_*` and `CF_*` variable (case-insensitively), plus
  `ROBLOX_API_KEY`, `DISCORD_TOKEN`, `DUCKDNS_TOKEN`, `SECRET_ID` and
  `SESSION_TOKEN_ID`. Launchers scrub known credentials before build/install;
  the Unix launcher removes all three prefixes and sets `umask 077`.
- Tunnel processes run with `--loglevel info` and an explicit empty config
  (`/dev/null`, or `NUL` on Windows). Ambient config files, tokens, trace output,
  metrics listeners and inherited `TUNNEL_*` logging settings cannot override the
  desktop app's settings.
- Event redaction recursively covers string keys and values in nested dicts,
  lists and tuples. Shutdown stops the children and joins output-reader threads
  before clearing the in-memory secret sentinels, so buffered shutdown echoes
  are redacted too.
- On Unix, data/settings directories are `0700` and files, including addons, are
  `0600`. On Windows, the current user is granted full control via `icacls`,
  while permissions inherited from the parent folder remain. The Python runtime
  dependency is hash-pinned and installed with
  `--require-hashes --only-binary=:all: --no-cache-dir`.
- Local conversion stdout reports map metadata but not the bearer token. The
  token stays in private map metadata and the final addon.
- The generated addon contains the public URL, map token, and signs — never the
  Roblox API key or Cloudflare tunnel token.
- Anyone with the addon can read that map's geometry. That is inherent to the
  loader architecture; treat the script as a per-map credential.

## Data locations

Default data folder:

- Linux: `$XDG_DATA_HOME/scprp-map-local` or `~/.local/share/scprp-map-local`
- macOS: `~/Library/Application Support/scprp-map-local`
- Windows: `%LOCALAPPDATA%\scprp-map-local`

Delete the default folder to remove local settings. Delete the selected data
folder to remove converted maps, asset caches and addon copies.

Maps stored on a node are different: **deleting a map in the Maps section deletes
its files from the node.** The app sends `DELETE /v1/map/<id>`, and the node
removes `maps/<id>/` — the uploaded place file, converted pages, meshes, palette
images, preview and metadata (`crates/bot/src/storage.rs:1238-1261`). The
shared, content-keyed asset caches (`unions/`, `terrain_assets/`) are not
per-map and are kept, and audit lines keep a hashed subject and the endpoint —
never the map id or its content — for up to 7 days. See
[TRUST.md](TRUST.md#does-deleting-a-map-remove-it-from-the-node). Tunnel token
files live in OS temporary storage instead and are removed after use. The app
never deletes the data/settings folders automatically. On Unix, settings and
data use private permissions (`0700` directories, `0600` files); on Windows,
the current user is granted full control while permissions inherited from the
parent folder remain. Keep them on a private, encrypted volume if
the map or account is sensitive.

A custom data folder gets a private nested `.gitignore` containing `*` and
`!.gitignore`; existing rules are replaced with those exact contents. The selected
folder cannot itself be a Git repository root or contain Git-tracked files. The
repository's root `.gitignore` also covers `/local-data`, `/scprp-map-local` and
`/.scprp-local`. **Save .lua** is stricter and refuses any destination inside a
Git worktree.

## Headless CLI

The same backend is available without the GUI:

```bash
# Convert and store a map (no key)
target/release/bot local-convert \
  --input map.rbxl --data-dir ./local-data --root Workspace/Map

# Or read one optional key line from stdin (no key in argv or environment)
target/release/bot local-convert --api-key-stdin \
  --input map.rbxl --data-dir ./local-data --root Workspace/Map \
  --creator-group-id <group-id>
# Send/paste the key on stdin; an empty line means no key.

# Bind first, then read the public URL from stdin
printf '%s\n' 'https://maps.example' | target/release/bot local-serve \
  --data-dir ./local-data --map-id <id> --public-url-stdin \
  --addon-output ./local-data/map.lua --bind 127.0.0.1:8787
```

Use a private data directory and, on Unix, a restrictive umask such as
`umask 077` when invoking the headless modes directly. `--addon-output` must be
outside any Git worktree or inside the selected private data folder; the data
folder cannot itself be a repository root.

`local-convert` prints JSON `progress` and `converted` events; conversion stdout
contains map metadata but never the map bearer token. `local-serve` prints a
JSON `bound` event before reading the URL, then a JSON `ready` event when the
addon is written and HTTP serving begins. The token is stored only in private
map metadata and embedded in the final addon. This is the protocol the desktop
app uses.

## Limitations

- The computer must stay awake and online while SCP:RP streams the map. This
  applies to a local provider; on a node the node serves the map itself.
- Newly uploaded Roblox meshes may wait for moderation before rendering.
- Old CSG-only unions that Roblox no longer exposes can still fall back to boxes.
- The addon cannot create arbitrary `MeshPart.MeshId` values or edit Terrain;
  the existing mesh/collider/block fallbacks still apply.
- The desktop workflow and a real Cloudflare quick tunnel were tested locally.
  Named-tunnel registration was tested, but the current tunnel has no ingress
  configuration or assigned public hostname; DuckDNS still points to the VPS,
  so named-tunnel ingress remains unverified. The resulting addon has not yet
  been validated on a live SCP:RP server.
- Dedicated-group asset ownership was tested against a mock Open Cloud API; no
  live Roblox group upload or in-game validation was performed.
- Meshes that remain linked to their original Roblox asset IDs can still reveal
  their original creators; the importer only anonymizes assets it uploads itself.

## Development tests

```bash
python3 -m venv .venv-local
.venv-local/bin/python -m pip install --disable-pip-version-check \
  --require-hashes --only-binary=:all: --no-cache-dir \
  -r requirements-local-app-dev.txt
.venv-local/bin/python -m black --check local_app.py tests/test_local_app.py
xvfb-run -a .venv-local/bin/python -m unittest discover -s tests \
  -p 'test_local_app.py' -v
```

The hash-pinned development requirements include the runtime drag-and-drop
dependency and Black. The Linux desktop CI job uses them under Xvfb; the
separate Windows desktop job and the launchers use the hash-pinned runtime
`requirements-local-app.txt`.

The workflow tests use fake child processes and need no network. Tk tests skip
automatically when no display is available.

## Optional standalone packaging

With [PyInstaller](https://pyinstaller.org/) installed, a one-file desktop build
can include the Rust backend:

```bash
pyinstaller --onefile --windowed --name scprp-map-importer \
  --add-binary target/release/bot:. local_app.py
```

On Windows use `target/release/bot.exe` as the source. `cloudflared` remains an
external prerequisite unless you also add its binary and verify its checksum.

## Support

Donations are voluntary:

```text
bc1q5jpctu3pueeaawel69r23r4dd90t5ew8n5swpe
```
