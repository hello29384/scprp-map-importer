# Trust: what this program does with your map, your account, and your PC

This page answers two questions a cautious first-time user actually asks:

1. Will this steal my map, my Roblox account, or my Discord token?
2. Is this a virus?

Every claim below points at the code that backs it. Where something can only be
true if you choose a particular setting, it says so. Where I could not verify a
claim, it says **not verified**. Nothing here asks you to take it on faith;
the last section is how to check it yourself.

## What this program actually is

Three separate parts:

| Part | What it is | Runs where |
|---|---|---|
| Desktop app | `local_app.py`, one Python file (Tkinter GUI) | Your machine |
| Bot / converter | the Rust binary `bot`, subcommands `local-convert` / `local-serve` | Your machine (desktop app); a server only for Discord |
| Node | the same binary, `bot node` server subcommand | A server — yours if self-hosted, or one you add in Settings |

For the desktop workflow, everything you touch runs on your machine. The node is
the only part that can live elsewhere, and only because you pointed the app at
one.

## Does it upload my map?

Short answer, and it depends on the provider you pick in Settings.

- **The default provider is a node (`SCP:RP Node`), and with it the place file
  *is* uploaded — to that node's operator**, who converts it on their own server.
  The Roblox API key the conversion uses is the operator's, held on their server;
  your machine never holds one in this mode. If that is not acceptable to you, do
  not use the node.
- **With a local provider it stays on your machine.** The place file is parsed and
  stored on your disk, and a small loopback web server on your machine serves the
  converted result into Roblox. Only Roblox assets the map refers to are fetched
  or uploaded to Roblox, and only if you opted in with your own key.

The precise version, because the details matter:

**Node mode (the default) uploads the place file to the node.** A fresh install
starts with the node provider selected and that node already configured
(`DEFAULT_NODE_URL`/`default_nodes()`, `local_app.py:74-80` and
`local_app.py:734-738`; the provider default is `local_app.py:797`), so the
first map converts without adding anything. You can replace it with a node of
your own in Settings, or switch to a local provider. The workflow branch at `local_app.py:2636-2642` sends
node imports to `_run_node()` and everything else to the local path. `_run_node()`
is at `local_app.py:3059` and reads the place file and posts its bytes to the
node (`local_app.py:2834` calls `read_node_import`; the bytes then go through
`node_import` at `local_app.py:2841`, or the job API). The node converts it with
**its own** key: the desktop app sends an empty key in node mode
(`local_app.py:4705`, `api_key="" if provider == PROVIDER_NODE`) and the node's
converter receives the server's required `ROBLOX_API_KEY`
(`crates/bot/src/config.rs:286`, handed to the child at
`crates/bot/src/node_jobs.rs:701`). The app also refuses to re-send a listed
local map to a node when the mode does not match (`local_app.py:5281-5286`: "A
listed local map must never be sent to a node endpoint"; checked at
`local_app.py:5356`). Node-side retention of
the uploaded file is described under [What a node operator can see](#what-a-node-operator-can-see).

**In local mode the desktop app never sends the place file anywhere.** That path
passes the file as `--input` (`local_app.py:2306-2329`, `build_convert_command`);
`bot local-convert` reads it from disk (`crates/bot/src/local.rs:106-119`) and
converts in-process (`crates/bot/src/local.rs:269-275`). Nothing carries the place
bytes out.

The only network egresses that exist during a **local** conversion:

- **(a) Roblox Asset Delivery** for union assets *referenced by the map*, at
  `https://apis.roblox.com/asset-delivery-api/v1/assetId`
  (`crates/bot/src/union_assets.rs:20`). Skipped entirely without a Roblox API
  key: `fetch_all` returns before creating a client
  (`crates/bot/src/union_assets.rs:161-165`).
- **(b) Roblox Open Cloud uploads** when a union, mesh or terrain piece becomes a
  runtime asset, at `https://apis.roblox.com`
  (`crates/bot/src/terrain_assets.rs:36`). Each is gated on a key:
  `crates/bot/src/terrain_assets.rs:114`,
  `crates/bot/src/carved_meshes.rs:61-70`,
  `crates/bot/src/double_sided.rs:45-57`. Without a key these are no-ops. **This
  is the only reason the advanced key exists in local mode:** a local conversion
  without a key keeps unions as boxes and terrain as blocks
  (`crates/bot/src/union_assets.rs:161-165`,
  `crates/bot/src/terrain_assets.rs:145-151`).
- **(c) Fetching a link you supply.** Only when you use `--url` rather than
  `--input`: `crates/bot/src/local.rs:262-264` routes it through
  `download_from_url` (`crates/bot/src/local.rs:345-353`), which checks the URL
  and resolves only public addresses
  (`crates/bot/src/commands/upload_url.rs:373-386`), refusing private, loopback
  and link-local targets. It fetches *your* link; it does not send your file. In
  Discord the same path is the `/upload-url` slash command
  (`crates/bot/src/commands/mod.rs:62`), not an HTTP endpoint.
- **(d) The Discord bot uploading converted assets**, if you import through
  Discord rather than the desktop app. Not running if you use the desktop app
  locally.

So: **if you pick a local provider — Cloudflare quick tunnel, Cloudflare named
tunnel, or Public URL / DuckDNS — the place file is never uploaded anywhere**
(`local_app.py:70-73` lists the providers; `local_app.py:2636-2642` is the only
branch that touches a node). What does leave your machine in that mode is the
*served* map data, because Roblox has to fetch it: the app runs `local-serve`
bound to loopback (`local_app.py:3109-3117` builds the command;
`crates/bot/src/local.rs:357-359` rejects non-loopback binds) and publishes it
through the tunnel you chose. Cloudflare, and anyone with your tunnel URL or
addon, can see the map being served. That is the loader working as designed.

The key is the advanced opt-in, not a requirement. The node path never needs
one from you, because the node holds its own. In local mode the field appears
only after you tick **Use my own Roblox API key for local conversion
(advanced)** (`local_app.py:78-85`), and it is offered only for a local provider
(`local_app.py:3772-3779`). With it on, only the assets the map refers to are
fetched or uploaded to Roblox; the place file itself still never leaves your
machine.

### Does deleting a map remove it from the node?

**Yes, if you delete it in the app's Maps section while the node provider is
selected.** The delete button calls `_delete_node_map` (`local_app.py:5717-5750`),
which authenticates and sends `DELETE /v1/map/<id>` (`local_app.py:2300-2303`,
`NodeClient.delete_map`). The node checks that the map belongs to your session
(`crates/bot/src/node.rs:1633-1670`, `delete_map_inner`) and calls
`Storage::node_revoke` (`crates/bot/src/storage.rs:640-649`), which delegates to
`Storage::revoke` (`crates/bot/src/storage.rs:1238-1261`). That takes the map out
of the token, map and group indexes and the in-flight conversion table first, so
no new request is served while it is being deleted (a page read already under
way can finish), then runs `tokio::fs::remove_dir_all` on `maps/<id>/`
(`crates/bot/src/storage.rs:1243-1257`; the directory is `data_dir/maps/<id>`,
`crates/bot/src/storage.rs:298-300`). That directory is the whole of the stored
map: the uploaded place file, the converted pages, extracted meshes and palette
images, the preview image and `meta.json`. Its bytes are also subtracted from
the storage total (`crates/bot/src/storage.rs:1258-1260`).

Two things are deliberately **not** deleted, and neither is that map's content:

- **The shared Roblox asset caches.** `unions/` (`crates/bot/src/union_assets.rs:226`)
  and `terrain_assets/` (`crates/bot/src/terrain_assets.rs:637-641`) live outside
  `maps/<id>/` and are keyed by content, not by map, so another map may still use
  the same assets. Deleting one map does not delete them.
- **Audit lines.** The node writes one line per administration action, and it is
  built from a timestamp, the endpoint, a **hashed** subject and a fixed reason
  (`crates/bot/src/node.rs:647-652`). A delete records
  `endpoint=/v1/map/:id` and the hashed subject (`crates/bot/src/node.rs:1629`)
  — not the map id, not a file name, not any content — and is retained up to 7
  days (`PRIVACY.md`:18).

So: deleting a map deletes its files from the node. Shared Roblox asset caches
and short-lived audit lines are not per-map data and are kept.

This only covers a map stored on a node. A local map lives in your data folder
and is removed by you, not by the app (see [LOCAL_APP.md](LOCAL_APP.md), Data
locations).

## What a node operator can see

Only applies if you choose node mode. The node is a person's server; treat it as
such. From `PRIVACY.md`:7-19, summarised:

- **Stored map data** — pages, meshes, preview image, sign text, in `maps/<id>/`,
  kept until you delete the map.
- **Map metadata** — id, name, coordinates, part counts, warnings, creation time
  and the map token, in `meta.json`.
- **Hashed install identity** — a random per-install ID, hashed, used for quota
  counters, retained for the current day plus one.
- **Hashed IP linked to those IDs** — to stop quota rotation, same retention.
- **Session token** — stored only on your machine, 24 hours, expires on its own.

The uploaded **place file itself is temporary**: it is written to the node only
as conversion input and deleted when conversion ends (`PRIVACY.md`:17). The code
deletes it in job cleanup (`crates/bot/src/node_jobs.rs:891-892`) and also on the
path where no child will read it (`crates/bot/src/node_jobs.rs:501-502`). The
converted result is the part that persists, until you delete the map.

## Can it touch my account or credentials?

It is built to hold as little as possible and to keep what it holds out of
places that leak:

- **The key is only ever yours, and only in local mode.** Node mode sends the
  app an empty key (`local_app.py:4705`) and the node's own server key does the
  work. For local conversion the GUI spawns
  `bot local-convert ... --api-key-stdin` (`local_app.py:2306-2329`), writes the
  key to the child's stdin then closes it (`local_app.py:3275-3300`, called at
  `local_app.py:2750-2753`), and drops its own reference (`local_app.py:2753`).
  The child reads one line from stdin (`crates/bot/src/local.rs:106-119`). There
  is no `--api-key` value flag, and unknown flags are rejected
  (`crates/bot/src/local.rs:805-851`). Keys shorter than 8 characters are
  refused when you save Settings (`local_app.py:3910-3917`). Neither the window
  nor the converter may write a core dump that could hold the key
  (`local_app.py:1114` and `local_app.py:1132`, applied at
  `local_app.py:6407`; the Rust side sets the same limit at
  `crates/bot/src/local.rs:126-145`).
- **Child environments are stripped.** `TUNNEL_*`, `CLOUDFLARE_*`, `CF_*` plus
  `ROBLOX_API_KEY`, `DISCORD_TOKEN`, `DUCKDNS_TOKEN`, `SECRET_ID` and
  `SESSION_TOKEN_ID` are removed before spawning (`local_app.py:1184-1198`; the
  same rule is written again for the Rust node's children at
  `crates/bot/src/local.rs:668-700`). The Unix launcher scrubs the same names
  from your shell before doing anything (`run-local-app.sh:8-16`).
- **Token files are private.** The named-tunnel token is written to a `0700`
  directory as a `0600` file in OS temp storage (`local_app.py:723-733`,
  `local_app.py:599-612`), passed to cloudflared as `--token-file`
  (`local_app.py:3231-3244`, inside `_start_named_tunnel` at
  `local_app.py:3222`), never in arguments. Data and settings dirs are
  `0700` and their files `0600` (`local_app.py:482-488` for the directories;
  settings themselves go to `local_app.py:433-434` and `local_app.py:599-612`);
  addons are written `0600`
  (`crates/bot/src/local.rs:554-652`).
- **The addon holds no Roblox or Discord credential.** Its template has exactly
  four placeholders — URL, TOKEN, SIGNS, HAS_SIGNS
  (`crates/bot/assets/HttpMapLoader.lua.in:1-4`) — and only those are substituted
  (`crates/lua-obfuscate/src/lib.rs:28-70`). TOKEN is a random per-map token
  (`crates/bot/src/storage.rs:2058-2067`): it lets whoever holds the addon read
  *that one map* from the addon's URL. Treat the addon as a secret; it is not a
  key to your Roblox or Discord account.

What the key *can* do is act as your Roblox account within whatever permissions
you gave it. Use a narrow key; `SECURITY.md`:58-63 recommends exactly that.

## Why it is not a virus

Not an assurance — evidence you can reproduce.

**The source is public and you can build it yourself.** The repo has
`Cargo.lock` (pinned dependencies) and all the Rust and Python source. Build the
converter with `cargo build --release -p bot`. The desktop app is one readable
Python file, `local_app.py` (~6.4k lines, plain Tkinter), launched by
`run-local-app.sh:149` as `"$VENV/bin/python" local_app.py --bot
target/release/bot`. You can read every line of it.

**The launchers download a binary only when `cargo` is missing, and verify it or
refuse.** `run-local-app.sh:55-56` builds with cargo when present; otherwise it
uses an existing `target/release/bot` (`run-local-app.sh:57-59`) or downloads a
prebuilt one (`run-local-app.sh:60-103`), checked against the release
`checksums.txt` — a mismatch aborts (`run-local-app.sh:93-97`), and a missing
`checksums.txt` means refuse (`run-local-app.sh:82-88`; the old "just try
`--help`" fallback was removed). The Windows launcher does the same
(`run-local-app.bat:55-97`). cloudflared is fetched once at a pinned version and
also checksum-checked (`run-local-app.sh:105-147`).

**What it writes, and what it does not.** It writes the data folder
`scprp-map-local` under your platform's data directory
(`local_app.py:423-434`), a hash-pinned Python venv at `.venv-local/`
(`run-local-app.sh:46-53`), `cloudflared` into the repo folder
(`run-local-app.sh:139-143`), and `target/` build output.

It does **not** register a service, start-up entry, scheduled task, login item or
shell profile edit. I grepped the launchers and app for `systemd`,
`LaunchAgents`, `LaunchDaemons`, `reg add`, `HKEY`, `schtasks`, `crontab`,
`hermes`, `Startup`, `.bashrc`, `.zshrc`, `.profile`: no matches in
`run-local-app.sh`, `run-local-app.bat` or `run-bot.sh`, and none in
`local_app.py` except the `icacls` call described next. Separately, `run-bot.sh`
is a server-side supervisor that pulls and rebuilds the *hosted Discord bot*
from git on a loop (`run-bot.sh`:2-8, `run-bot.sh:91-125`); the desktop app does
not use it.

**It asks for no elevated permissions.** Nothing runs as root or Administrator
and nothing sets capabilities. I grepped the launchers and app for `sudo`,
`setcap`, `icacls`, `chmod`: the shell launchers `chmod 755` only their own
downloaded files (`run-local-app.sh:98-100,143`). On Windows, `local_app.py`
calls `icacls` with `/inheritance:r /grant:r` for **your own** user SID on files
it creates, and fails if that fails (`local_app.py:459-479`). That is a
permission *restriction*, not a privilege escalation, and it needs no admin
rights. There is no code-signing: the prebuilt binaries are **not signed**. They
are only hash-checked, and only when you let the launcher download them.

**Distrust it anyway.** That is the correct instinct. Run it in a VM with a
throwaway Roblox key. Build it from source instead of using the release binary.
Read the diff before you run an update. None of the claims above depend on you
trusting the author; they depend on the code being visible, which it is.

## How to check for myself

1. **Build from source and compare.** `cargo build --release -p bot`, then
   `sha256sum target/release/bot` against the release `checksums.txt` entry. Byte
   equality will differ across toolchains, so a difference is not proof of
   malice — but `bot --build-info` (`crates/bot/src/local.rs:198-204`, with the
   commit string set at build time) prints the commit it was built from.
2. **Grep the network calls.** `grep -rn "reqwest\|Client::\|TcpStream" crates/bot/src`
   — the only `roblox.com` hosts are the two files cited above, and the addon
   talks only to the URL you give it (`crates/bot/assets/HttpMapLoader.lua.in:1,206`).
3. **Grep what it writes.** `grep -rn "fs::write\|write_all\|create_dir_all" crates/bot/src`
   and read the enclosing functions; the addon and its metadata go to the
   private data folder (`crates/bot/src/local.rs:554-618`,
   `crates/bot/src/local.rs:626-652`).
4. **Grep the GUI's one network door.** Every node call funnels through
   `_node_request` (`local_app.py:1612-1664`, `_node_json_request` at
   `local_app.py:1667-1675`, `NodeClient._request` at `local_app.py:2229`) and
   every caller is in the node path. There is no update checker and no other
   outbound call in the GUI.
5. **Read the docs that go with this page.** `SECURITY.md` (secrets, hardening)
   and `PRIVACY.md` (data map); `LOCAL_APP.md` covers desktop behaviour and
   limits.

## What is not verified

- Named-tunnel ingress is untested against a live SCP:RP server (`README.md:94-97`).
- Whether a given Roblox API key is scoped narrowly enough is your decision. The
  code only ensures the key is not logged, passed in argv, or written to disk.
- The prebuilt binaries are not code-signed. Integrity rests on the release
  `checksums.txt` over HTTPS, not on a signature.
- The release publishes only the two desktop executables; the `bot-*` binaries
  and the app's source archives are not attached. The source-tree launchers
  that fetch a prebuilt `bot-*` (`run-local-app.sh:60-99`,
  `run-local-app.bat:55-88`) therefore have nothing to download from a 1.0.0
  release, and refuse if `cargo` is absent.
