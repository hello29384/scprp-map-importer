# Changelog

## 1.2.0

- The addon now registers ten `:addoncommands` entries instead of one:
  **Map: load/resume**, **status**, **stop**, **clear**, **go to map**,
  **place here**, **original position**, **debug**, **diagnose** and
  **ungroup**. The combined button keeps its typed actions
  (`/command map status`, `... goto <id>`, and so on), and the `!map...` chat
  commands remain for hosts that provide the undocumented `chatted` event.
- Each registration is isolated, so a host that rejects one command cannot
  prevent the remaining buttons or the chat fallback from being set up.
- Whether a real host displays all ten registrations is not yet verified; some
  have been reported to keep only one command or overwrite earlier ones.
- Windows: the data folder is granted to the current user by SID parsed from
  `whoami /user`, with inherited entries kept so the owning process can still
  read the folder back.

## 0.1.0

- Generated addons now leave sign text out by default. Opt in with `signs:True`
  on Discord commands or `signs=1` on the node API; legacy `no-signs:True` and
  `remove_text=1` are still accepted and always win when both are set. Stored
  maps and their sign rows are retained — rebuilding the addon with either
  choice does not delete data. No-text addons still build the sign GUIs with
  hidden labels and cannot restore the text later in the same session.
- Local-first desktop app with drag-and-drop map import, automatic conversion,
  Cloudflare quick/named tunnel and manual public URL support, inline addon
  script, copy/save controls, settings, logs and clean shutdown.
- Dark-themed Tkinter UI and voluntary Bitcoin donation footer.
- Headless `local-convert` / `local-serve` modes that reuse the Rust pipeline,
  bind loopback before publishing a tunnel, load only the selected map, and
  send the Roblox API key only over stdin (never arguments, environments,
  settings, logs or addons). Conversion stdout omits the map bearer token.
- Private local data/settings/addons (`0700` directories and `0600` files on
  Unix; current-user-only DACLs on Windows), custom data folders with a private
  nested `.gitignore`, Git-root data-folder rejection, and **Save .lua** refusal
  inside Git worktrees. Root ignores cover `/local-data`, `/scprp-map-local` and
  `/.scprp-local`.
- Child environments strip every `TUNNEL_*`, `CLOUDFLARE_*` and `CF_*` variable
  plus `ROBLOX_API_KEY`, `DISCORD_TOKEN`, `DUCKDNS_TOKEN`, `SECRET_ID` and
  `SESSION_TOKEN_ID`; launchers scrub known credentials, Unix uses `umask 077`,
  and tunnel processes use info logging with an explicit empty config.
- Recursive event redaction covers nested payloads and shutdown echoes; secret
  sentinel references are dropped only after every output reader exits.
- Cloudflare named-tunnel mode using
  `cloudflared tunnel --config /dev/null --no-autoupdate --loglevel info run` with
  `--token-file <private-temp-path>` in OS temporary storage rather than the data
  folder. POSIX uses `0700`/`0600`, Windows uses current-user-only DACLs via
  `icacls`, stale current-user directories older than one hour are cleaned, and
  cloudflared 2025.4.0+ is preflight-checked. The directory is deleted after
  registration, failure or shutdown.
- Optional Roblox creator group selection through `ROBLOX_CREATOR_GROUP_ID`,
  Settings or `--creator-group-id`; creator-namespaced asset caches and generic
  `Model`/`Image` asset metadata with empty descriptions. Generated glTF metadata
  is limited to `asset.version: "2.0"` and generic `Mesh` node/mesh names.
- Roblox network/upload errors persist only safe status/category information,
  never raw response bodies, operation error objects, or signed/full URLs.
- Local HTTP rate limiting defaults to 120 requests/minute per caller IP.
- Optional private Cloudflare Worker fetch proxy for `/upload-url`
  (`UPLOAD_PROXY_URL`/`UPLOAD_PROXY_TOKEN`), with authenticated streaming,
  per-hop redirect validation, tracking-header stripping, a byte cap and no
  direct fallback. Link loggers see Cloudflare egress instead of the bot IP.
- Hash-pinned Python runtime requirements; Linux desktop CI uses the
  hash-pinned `requirements-local-app-dev.txt`, with a separate Windows desktop
  test job.

### Initial release

- `.rbxl`/`.rbxlx` parsing, normalisation, optimisation, terrain, unions,
  light fitting, signs/SurfaceGuis, groups, z-fighting separation.
- Discord commands: `/upload`, `/upload-url`, `/maps`, `/map-info`, `/script`,
  `/rotate`, `/delete`, `/revoke`, `/help`.
- Per-map ownership by Discord user and server; maps are invisible across
  servers. Server admins can list maps in their server but cannot manage
  another user's map. Legacy maps are admin-only.
- Per-server handler roles (`HANDLER_ROLE_IDS`) with `HANDLER_ROLE_ID` fallback.
- HTTP manifest/batch API with gzip, Roblox IP allowlist, per-map in-flight cap
  and per-caller-IP rate limiting.
- Process-wide and per-server storage/map caps; a bounded upload queue with
  position feedback.
- Mesh decals drawn on a `SurfaceGui`/`ImageLabel` with the old `Decal` path as
  fallback.
- Luau loader simulator in CI, parser/unit/integration tests, clippy gate.
- MIT license.
