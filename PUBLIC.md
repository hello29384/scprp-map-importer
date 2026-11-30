# SCP:RP Map Importer — public hosted service

## What this is

The SCP:RP Map Importer turns a Roblox `.rbxl` map into a self-contained loader
addon for SCP:RP. With the hosted service you drop a place file into the app and
get a ready-to-paste script; you do not run a Discord bot, a server, or a tunnel.

The hosted path is a community service run by a single operator. Maps are served
from the configured operator-run node.
It is provided as is, without warranty: the node can be busy or offline, maps
can be removed, and the service can change or stop. Test important maps in game
before relying on them.

## How it works

1. The app generates a private random install ID on your machine and uses it to
   activate a session with the node. The session token is scoped and valid for
   24 hours; the app renews it automatically.
2. Dropping a place file uploads the raw file to the node. The node converts it
   server-side and returns the finished addon script.
3. The addon is baked with a per-map token and points at the node. Once the node
   has converted the map, you can close the app — the node keeps serving it.

The Roblox API key used for server-side conversion belongs to the operator's
Roblox alt account. It stays on the operator's node and is never shipped in the
app, sent to your computer, or put in the addon. You never need it or see it.

## First use

1. Open the app (`run-local-app.sh` on Linux/macOS, `run-local-app.bat` on
   Windows). The launcher sets up its helper and the bot binary.
2. On first run, the **Getting started** note says that publishing needs a
   node and that the app already ships with one selected: you do not need a
   Roblox key, an operator code, a one-time code, a Discord account,
   cloudflared, or a server. The default provider is the node.
3. Drop a `.rbxl` (`.rbxlx`, `.rbxm` and `.rbxmx` also work) file onto the app
   window, or use the file chooser. Progress appears in the **Log** tab. The app
   activates, uploads the file, and shows the finished script in **Addon
   script**.
4. Click **Copy script**. In SCP:RP, add it with **ADD ADDON** — do not use
   **Run Once**.
5. In game, open **`:addoncommands`** and press **Map: load/resume**; the other
   nine buttons each run one action. Whether a real host shows all ten
   registrations is unverified — if only one appears, use that button's typed
   actions.

The **Maps** tab lists maps published by your install. Select one to copy its
addon again, copy its map token, or delete it.

## Privacy and data

What the node stores:

- A hash of your random install ID (the raw ID is never stored in plain form).
- A hash of your IP address, used for fallback identity and activation rate
  limiting.
- The uploaded place data while converting, and the derived map files (stored
  pages and metadata) that the addon loads from.
- Audit timestamps: one line per action with the endpoint, a hashed subject, an
  HTTP status and a fixed reason label.

Raw install IDs, one-time codes, session tokens, map tokens and the operator's
Roblox key are never logged or echoed in errors. Backups of map data are kept
for **14 days** and then removed.

To delete a map, select it in the **Maps** tab and click **Delete map**. This
deletes its files from the node: the uploaded place file, the converted pages
and meshes, the preview and its metadata. The node also accepts
`DELETE /v1/map/<id>` for maps owned by your install; deleting frees your
quota. A deleted map stops being served immediately. The shared Roblox asset
caches on the node are not per-map and are kept, and any backup ages out within
14 days.

Treat the generated addon as a credential: anyone who has it can read that
map's geometry.

## Limits and acceptable use

Per install (one install ID = one account; do not share an install between
people or run multiple accounts from one install):

- **5 maps / 256 MB** of stored map data.
- **10 imports per hour.**
- **10 activations per hour per IP.**

Uploads are also capped at **100 MB** per file.

Use this service only for maps you are allowed to import. Do not upload illegal
or indecent content, and do not attempt to abuse or gain access to the
operator's Roblox account or API, probe or bypass the node's limits, or
impersonate another install. Abuse can result in revocation: the operator can
revoke a specific session by its `jti`, or rotate the signing secret to
invalidate every session at once. Revocation is by session id, not by
install-ID hash (hashes cannot be reversed to a specific install). A revoked
session stops working immediately; the app will ask for a new one on its next
import.

## Troubleshooting

| Message | What it means |
| --- | --- |
| `Too many requests` / `The node is busy or rate-limited. Try again shortly.` (429) | You hit an hourly limit (10 imports or 10 activations per IP) or the node is busy. Wait and retry. |
| `Converters busy` (429) | The node's conversion slots are in use. Try again shortly. |
| `Quota exceeded` (403) | You have too many maps or too much stored data (5 maps / 256 MB). Delete maps in the **Maps** tab. |
| `The map is too large for the node (100 MB limit).` / `Upload too large` (413) | The file exceeds the 100 MB upload cap. Reduce or split the map. |
| `Unsupported media type` (415) | Use a `.rbxl`, `.rbxlx`, `.rbxm` or `.rbxmx` place file. |
| `Unauthorized` / `Automatic activation was refused by the node.` (401) | The session was rejected or revoked, or a code was invalid. The app re-activates automatically; if it keeps failing, check the Node URL in Settings and report it through GitHub issues. |
| `Could not reach the map node. Check the Node URL in Settings.` | Network/DNS problem or the node is down. Check your connection and retry; if the address is wrong, fix or replace it in **Settings → Nodes**. |
| `could not convert map` / `Conversion failed` (500) | The node could not convert that file. Check the **Log** tab, retry, and report a reproducible failure. |
| Addon pasted but the map does not load | Make sure you used **ADD ADDON**, then open **`:addoncommands`** and press **Map: load/resume** (or **Map: diagnose**). If only one button appears, use **Map: load/resume** with a typed action. |

For anything else, open an issue on the project's GitHub issue tracker:
<https://github.com/hello29384/scprp-map-importer/issues>. The app's **Diagnostics**
button collects version, path, provider and recent log lines with secrets
redacted; include it when reporting a problem.

### Using your own key instead

If you do not want to use the shared node, run the app fully locally. In
**Settings**, change **Tunnel** to a Cloudflare quick tunnel, a named tunnel, or
a public URL you manage. A local provider then offers the **Use my own Roblox
API key for local conversion (advanced)** checkbox; tick it and paste your own
Roblox Open Cloud key (with `asset:read` and `asset:write`; optionally set a
creator group ID). Conversion
and serving happen on your machine, nothing is uploaded to the shared node,
and the addon points at your tunnel or URL instead. See [LOCAL_APP.md](LOCAL_APP.md)
for setup and limitations. Keep the app and tunnel online while SCP:RP loads
the map.

## Using your own node

You can also point the app at any compatible node instead of the shared one.
See [deploy/DOCKER.md](deploy/DOCKER.md) to run the node yourself. In the app,
open **Settings → Nodes** to add a node by name and URL, remove nodes, and pick
the active node from the selector in the header. A fresh install already has
the shared public node selected, so you only add one to replace it.

Running your own node means providing your own Roblox API key for server-side
conversion, and you are responsible for how that key and your node are used —
including abuse and the account's Roblox terms of service. The shared node asks
for no key and no operator code.

## Support

Donations are voluntary: `bc1q5jpctu3pueeaawel69r23r4dd90t5ew8n5swpe`.
