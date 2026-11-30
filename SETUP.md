# Beginner setup (Linux, Windows, macOS)

> **Just want the local app?** Run `./run-local-app.sh` (Linux/macOS) or
> `run-local-app.bat` (Windows), drop a `.rbxl` file, and copy the generated
> script. See [LOCAL_APP.md](LOCAL_APP.md); no Discord bot or VPS is required.
> The desktop launchers strip inherited credentials before build/install, use
> private data/settings/addon permissions, and install the hash-pinned Python
> runtime dependency with `--require-hashes --only-binary=:all: --no-cache-dir`.
> Named tunnels keep tokens only in private OS temporary storage and require
> cloudflared 2025.4.0 or newer.

This guide assumes you have never run a Rust project. You will:

1. install the tools,
2. build the bot,
3. create a Discord application and configure `.env`,
4. run the bot locally,
5. optionally give Roblox a public HTTPS URL with cloudflared,
6. upload a map and load it in SCP:RP.

If you only want to click around, you can stop after step 4. The bot can parse
maps and generate addons without Roblox or a public URL; the addon just cannot
fetch the map in game until Roblox can reach the bot.

> **The `.env` file is secret.** It contains your Discord bot token (and maybe
> a Roblox API key). Never upload it, paste it, or commit it. The addon you
> generate also contains a per-map token: share it only with trusted staff.

## 1. Install the tools

You need **Rust**, **Git**, and a **C/C++ build toolchain** (Rust compiles a
few native dependencies). All commands are typed in a terminal:

- Linux: Terminal
- macOS: Terminal (`/Applications/Utilities/Terminal.app`)
- Windows: PowerShell (Start menu → “Windows PowerShell”)

### Linux (Debian / Ubuntu / Mint)

```bash
sudo apt update
sudo apt install -y build-essential pkg-config cmake git curl ca-certificates
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
# accept the default install, then:
source "$HOME/.cargo/env"
```

For Fedora use `sudo dnf groupinstall "Development Tools"` and
`sudo dnf install pkgconf-pkg-config cmake git curl`, then run the rustup
install line. On Arch: `sudo pacman -S base-devel cmake git curl`, then rustup.

### macOS

```bash
xcode-select --install          # installs the C compiler and git
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"
```

If `xcode-select` says the tools are already installed, continue. Homebrew is
optional but useful for cloudflared later.

### Windows

1. Install **Git for Windows**: https://git-scm.com/download/win
2. Install **Rust** with rustup: https://rustup.rs
   - When rustup asks, allow it to install the **Visual Studio C++ Build
     Tools**. If it doesn't, install “Build Tools for Visual Studio” from
     Microsoft and select “Desktop development with C++”.
3. Close and reopen PowerShell so `cargo` is on `PATH`.

Check all three:

```bash
cargo --version
rustc --version
git --version
```

If `cargo` is not found, reopen the terminal (or run
`source "$HOME/.cargo/env"` on Linux/macOS).

## 2. Get the project and build it

Put the project somewhere you can write to. If you received a folder, `cd`
into it. If it is a git repository:

```bash
git clone <your-repository-url> scprp-map-bot
cd scprp-map-bot
```

Build once (this may take several minutes the first time):

```bash
cargo build --release -p bot
```

Use `--release`; a map conversion is much slower without it. Later, if you
change code, rebuild with the same command.


## 3. Create the Discord bot

1. Go to https://discord.com/developers/applications and click **New
   Application**. Name it anything.
2. Open **Bot** in the left sidebar → **Reset Token** → copy the token.
3. Open **OAuth2 → URL Generator**:
   - Scopes: `bot` and `applications.commands`
   - Bot permissions: at least **Send Messages**, **Attach Files**, **Read
     Message History**, and **Use Slash Commands**
   - Open the generated URL and invite the bot to your server.
4. In Discord, enable **Settings → Advanced → Developer Mode**.
5. Create a staff role (for example `Map Handler`), right-click it → **Copy
   Role ID**.
6. Create a private channel that only that role can read. The generated addon
   contains a map token and is posted there.

No privileged gateway intents are needed.

## 4. Configure `.env`

From the project folder:

**Linux / macOS**

```bash
cp .env.example .env
nano .env          # or: open -e .env
```

**Windows (PowerShell)**

```powershell
Copy-Item .env.example .env
notepad .env
```

Fill in at least:

```dotenv
DISCORD_TOKEN=paste-your-bot-token-here
PUBLIC_BASE_URL=https://example.com
HANDLER_ROLE_ID=paste-the-role-id-here
HTTP_BIND=127.0.0.1:8787
DATA_DIR=./data
```

Notes:

- `PUBLIC_BASE_URL` must be the public HTTPS URL Roblox will call, with no
  trailing slash. It is baked into every addon. For now you can put a
  placeholder and fix it after step 6; just re-upload the map afterwards.
  `sslip.io` hostnames contain the public IP; use a domain or provider
  hostname if you don't want the IP in the addon.
- `HANDLER_ROLE_ID` is the fallback handler role. Server administrators can
  always use the commands, and `HANDLER_ROLE_IDS` can set a role per server.
- `HTTP_BIND=127.0.0.1:8787` keeps the HTTP API on this machine; cloudflared
  (step 6) will forward to it. If you use a reverse proxy instead, configure
  its address here.
- Optional: `ROBLOX_API_KEY=...` enables union downloads and terrain meshes for
  the **Discord bot**. The desktop app does not read this variable; enter its key
  in Settings instead. Create it at
  <https://create.roblox.com/dashboard/credentials?activeTab=ApiKeysTab>
  with the **Assets** API: **Read** (`asset:read`) to download union parts and
  **Write** (`asset:write`) to upload generated meshes/terrain. Older docs call
   the read permission “Legacy Asset”. Without a key, linked unions are boxes
   and terrain is blocks.
- Optional: `ROBLOX_CREATOR_GROUP_ID=<positive-group-id>` uploads assets under a
  dedicated Roblox group. The key must have permission to create assets for that
  group. When unset, the bot introspects the key owner's user ID. Asset caches
  are creator-namespaced, so changing the creator causes separate uploads.
  Uploaded asset names are only `Model`/`Image` with empty descriptions; Roblox
  still publicly shows the creator, and bytes/geometry/asset IDs remain linkable.
- `HANDLER_ROLE_ID` is the fallback handler role; `HANDLER_ROLE_IDS=guild:role,...`
  can give each server its own. Server admins can always run commands.
- Optional but recommended: `UPLOAD_PROXY_URL` and `UPLOAD_PROXY_TOKEN` route
  `/upload-url` fetches through the private Cloudflare Worker in `worker/` so
  link loggers see Cloudflare egress instead of the VPS IP. Both settings are
  required; the token must be at least 32 characters. Deploy the Worker first:
  `npx wrangler deploy --config worker/wrangler.toml`, set its `PROXY_TOKEN`
  secret to the same value, then put the full `/fetch` endpoint in the URL. The
  bot fails closed if the proxy is down and never falls back to a direct fetch.
- `GUILD_STORAGE_MAX_MB` (default 2048) and `GUILD_MAX_MAPS` (default 50)
  cap each server; `USER_MAX_MAPS` (default 0) optionally caps maps per user
  in a server; `UPLOAD_QUEUE` (default 8) bounds waiting uploads.
- Never add quotes around values unless the value really contains quotes.

## 5. Start the bot

From the project folder, with `.env` in that same folder:

```bash
cargo run --release -p bot
```

You should see messages like:

```text
HTTP server listening on 127.0.0.1:8787
connected to Discord as YourBot
slash commands registered
```

Leave this terminal open. Check the health endpoint in a browser:
http://127.0.0.1:8787/healthz — it should say `ok`.

If it says `HANDLER_ROLE_ID is required`, edit `.env` and restart. If port 8787
is busy, change `HTTP_BIND` (for example `127.0.0.1:8790`), restart, and use the
same port in step 6. To validate configuration without starting Discord/HTTP:

```bash
cargo run --release -p bot -- --check
```

Slash commands can take a few minutes (sometimes longer) to appear the first
time. If they never appear, re-check the invite scopes and re-invite the bot.

## 6. Give Roblox a public HTTPS URL

Roblox game servers cannot reach `127.0.0.1`. For testing, a free Cloudflare
Quick Tunnel is the easiest option.

Install **cloudflared** from Cloudflare's official instructions:
https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/downloads/

- macOS with Homebrew: `brew install cloudflared`
- Windows: install it, then use `cloudflared` in PowerShell
- Linux: use the package/instructions on that page

While the bot is running, open a **second** terminal and run:

```bash
cloudflared tunnel --url http://127.0.0.1:8787
```

Copy the printed `https://....trycloudflare.com` address. Put it in `.env`:

```dotenv
PUBLIC_BASE_URL=https://that-address.trycloudflare.com
```

Stop the bot (Ctrl+C) and start it again. Quick-tunnel addresses change every
time cloudflared restarts, so you must update `.env`, restart the bot, and
re-upload the map if the tunnel URL changes. For a permanent address, use a
named Cloudflare tunnel or a domain/reverse proxy (Caddy/nginx) with TLS.

The HTTP API accepts only Roblox IP ranges by default (`ALLOWED_IPS=roblox`) and
limits each caller IP to 120 requests/minute by default
(`RATE_LIMIT_PER_MIN`). A local cloudflared/reverse proxy is trusted by default,
so do not change `TRUSTED_PROXIES` unless you know why. The local desktop app
uses the same rate-limit default.

## 7. Make and load a map addon

1. In your private Discord channel, run `/upload` and attach a `.rbxl` file
   (`.rbxlx`, `.rbxm`, `.rbxmx` also work; XML files are much larger).
2. Wait for the reply. It shows parts, pages, script size, signs, warnings,
   a top-down `Map_<id>.png`, and the `.lua` addon.
3. In SCP:RP, create a **server addon**, paste the whole `.lua` file, and
   enable it **continuously** (not “Run Once”).

   > **Use ADD ADDON, not RUN ONCE.** In the Server Addons panel, the green
   > **ADD ADDON** button installs the script persistently; the red
   > **RUN ONCE** button is a one-shot test capped at 10 seconds
   > (`MAX EXECUTION TIME: 10s` / `Timeout >= 1?: false`). The loader needs
   > the persistent addon so it can stream the map pages over time.
4. As the server host, open `:addoncommands` and press **Map: load/resume**
   (or run `/command map`). Every action also has its own button: **Map:
   status**, **stop**, **clear**, **go to map**, **place here**, **original
   position**, **debug**, **diagnose**, **ungroup**. The combined button also
   takes a typed action: `/command map status`, `stop`, `clear`, `goto <id>`,
   `here`, `original`, `debug`, `diagnose`, `ungroup`. Whether a real host
   shows all ten registrations is unverified. The older `!mapload` chat command
   only works on hosts that provide the undocumented `chatted` event.

   **`/command map debug` intentionally throws an error** to print its stats
   in the Server Addons log/window (`"error" called (parts a of a ...)`). That
   is normal and does not start a load; use **Map: load/resume** for that.
5. If the map does not load, read the bot terminal and the in-game Server
   Addons error window. If the bot log shows no HTTP requests at all, run
   `/command map diagnose` and copy its log line; it reports whether `http`,
   `jsonDecode` and `task.spawn` are available and whether `/v1/manifest`
   succeeded. Common causes are in the next section.

Upload the same file again to get a fresh addon (for example after changing
`PUBLIC_BASE_URL` or toggling `signs`). `/maps` lists stored maps;
`/revoke id:<id>` or `/delete id:<id>` deletes one and invalidates its token;
`/script id:<id>` returns the addon again; `/map-info id:<id>` shows details;
`/rotate id:<id>` replaces the token. Maps are owned by the Discord user who
uploaded them, in the server they were uploaded in, so only that user can
read the script or manage them.

## 8. Keep it running

**Linux (systemd, recommended for a VPS)**

Create `/etc/systemd/system/scprp-map-bot.service` (replace `YOUR_USER` and
`<user>` with your account name, and the paths if needed):

```ini
[Unit]
Description=SCP:RP map import bot
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=YOUR_USER
WorkingDirectory=/home/<user>/scprp-map-bot
EnvironmentFile=/home/<user>/scprp-map-bot/.env
ExecStart=/home/<user>/scprp-map-bot/target/release/bot
Restart=always
RestartSec=5

[Install]
WantedBy=multi-user.target
```

Then:

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now scprp-map-bot
sudo systemctl status scprp-map-bot
journalctl -u scprp-map-bot -f
```

**macOS / Linux without systemd**

```bash
nohup ./target/release/bot >> bot.log 2>&1 &
```

Stop it with `Ctrl+C` if in the foreground, or find its PID with
`pgrep -f target/release/bot` and `kill <pid>`.

If this is a local-only checkout with no `origin` remote, `./run-bot.sh` also
works: it builds, starts and restarts the bot, and automatically skips update
polling. Set `POLL=0` to disable update checks explicitly.

**Windows**

The simplest reliable option is to leave `cargo run --release -p bot` running
in a PowerShell window. For start-on-login, create a **Task Scheduler** task
that runs `target\release\bot.exe` with “Start in” set to the project folder.
(The program loads `.env` from its working directory, so the start folder
matters.) Tools like NSSM can also run it as a Windows service.

After changing code or configuration, rebuild and restart:

```bash
cargo build --release -p bot
```

## 9. Common problems

| Symptom | Fix |
| --- | --- |
| `cargo: command not found` | Reopen the terminal; on Linux/macOS run `source "$HOME/.cargo/env"`. |
| Compiler/linker errors about `cc`, `link.exe` or C++ | Install the C++ build tools (Linux: `build-essential`; Windows: VS Build Tools). |
| `missing required environment variable HANDLER_ROLE_ID` | Add `HANDLER_ROLE_ID` to `.env`. |
| Slash commands missing | Wait a few minutes; confirm the bot was invited with `applications.commands`; re-invite. |
| `HTTP 403` in game / “rejected HTTP request” in log | Check the rejected IP. Roblox custom servers can egress outside `roblox` ranges; add that IP to `ALLOWED_IPS` or use `ALLOWED_IPS=any` (the API still requires the map token and is rate-limited). Behind a proxy, keep `TRUSTED_PROXIES`/`CLIENT_IP_HEADER` correct. |
| In-game map fetch fails | `PUBLIC_BASE_URL` must be the exact public HTTPS tunnel/proxy URL, no trailing slash; restart after changing it and re-upload the map. |
| Terrain is missing or appears as blocks | Set a Roblox API key with the right permissions; new meshes may be in Roblox moderation for a while. Without a key, blocks are expected. |
| Unions are solid boxes | No API key (or the asset is old-style/unreadable). See the project documentation. |
| Addon too long to paste | Addons leave sign text out by default. Use `signs:True` only if you need the text baked in; legacy `no-signs:True` still leaves it out. |
| Port already in use | Change `HTTP_BIND` in `.env`, restart, and update the cloudflared/proxy target. |
| Permission denied writing data | Run from a writable folder or set `DATA_DIR` to a writable path. |

For deeper details, see [README.md](README.md), [ARCHITECTURE.md](ARCHITECTURE.md),
and the project documentation.
