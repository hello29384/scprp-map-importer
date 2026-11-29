# Contributing

Thanks for helping improve the project. This file covers the practical parts;
see [ARCHITECTURE.md](ARCHITECTURE.md) for how the system fits together.

## Prerequisites

- A recent stable Rust toolchain (`rustup` recommended).
- Optional: Python 3.10+ with Tkinter for the local desktop app, and
  `tkinterdnd2` from `requirements-local-app.txt` for drag-and-drop.
- Optional: a Roblox Open Cloud API key for asset-upgrade paths, and a real
  `.rbxl`/`.rbxlx` for end-to-end tests.
- Optional but useful for addon work: the `luau` CLI and an SCP:RP test server.

## Build and test

```bash
cargo build --release -p bot
cargo test --workspace
cargo clippy --workspace --all-targets
node --test worker/test/index.test.js

# Local desktop app (Tk tests skip automatically without a display)
python3 -m venv .venv-local
.venv-local/bin/python -m pip install --disable-pip-version-check \
  --require-hashes --only-binary=:all: --no-cache-dir \
  -r requirements-local-app-dev.txt
.venv-local/bin/python -m black --check local_app.py tests/test_local_app.py

# Tk GUI tests: run on an isolated Xvfb display, never on your live desktop
tests/run_gui_headless.sh
```

### Running the Tk GUI suite headlessly

`tests/test_local_app.py` contains Tk smoke tests. Do **not** run them with
your desktop's `DISPLAY` (usually `:0`): the test windows raise themselves,
steal focus and share your clipboard. Use the runner instead:

```bash
# Default: Xvfb at ~/.local/bin/Xvfb (or Xvfb on PATH), display :97 or the
# next free one, screen 1600x1000x24. The runner exports DISPLAY=:N only to
# the unittest process and kills the server when it exits.
tests/run_gui_headless.sh

# Use a specific python (e.g. the dev venv) or display number:
PYTHON=.venv-local/bin/python GUI_TEST_DISPLAY=97 tests/run_gui_headless.sh
```

The runner prints the unittest result and the path of one PNG captured from
the virtual display. It **refuses** to start without an isolated display: if
Xvfb is missing, or `GUI_TEST_DISPLAY=0` is requested, it exits with an error
instead of falling back to `:0`. Override the Xvfb binary with `GUI_TEST_XVFB`.

Xephyr is deliberately not used as a fallback. It is an X server whose
framebuffer must be drawn into a window on a parent X server (it cannot run
headless without `DISPLAY`), so it would still put a window on your desktop.
Install Xvfb for a fully isolated display instead.

Run clippy before sending a change; CI treats warnings as failures. Formatting
follows normal rustfmt style, but the repository does not currently enforce a
`cargo fmt --check` gate. The hash-pinned development requirements include the
runtime drag-and-drop dependency and Black. Linux desktop CI installs them and
runs under Xvfb; the separate Windows desktop job and desktop launchers use the
hash-pinned runtime `requirements-local-app.txt`.

Some tests are `#[ignore]`d because they need external inputs:

```bash
# whole upload/serve pipeline on a real map (no API key needed)
MAP=/path/to/map.rbxl cargo test -p bot --release real_map -- --ignored --nocapture

# terrain audits (require MAP and often TEXTURES/TERRAIN_COLLIDERS)
MAP=/path/to/map.rbxl cargo test -p rbx-map --release map_ -- --ignored --nocapture
```

The normal suite must pass without a map, network or API key.

## Map fixtures

Do not commit third-party or copyrighted maps. Prefer small hand-written XML
fixtures in tests (many existing tests build XML inline). If a regression needs
a large file, keep it out of git and document the `MAP=` invocation in the test
or PR description.

## Editing guidelines

- Keep parsing independent of the network and Discord. `rbx-map` should remain
  usable as a library.
- Never add code that executes or evaluates place scripts, or trusts
  strings/paths from an uploaded file.
- Update tests and docs with behaviour changes. the project documentation is the engineering
  log: record sandbox findings, failed designs and in-game checks there.
- If you change conversion output, remember `CONVERTER_VERSION` changes, so
  re-uploads re-convert and Roblox assets may be recreated. Asset caches are
  namespaced by creator; changing `ROBLOX_CREATOR_GROUP_ID` intentionally causes
  separate uploads.
- When changing the wire protocol (`/v1/batch`, lean rows, page size), keep the
  addon and server compatible and add tests in `storage.rs`/the audit examples.
- When changing terrain, unions or colliders, run the relevant audits and
  prefer a small synthetic test in `terrain.rs`/`slab.rs` over an unverifiable
  large-map claim.
- Keep generated glTF and outer Roblox metadata generic. Do not persist raw
  Roblox response bodies, operation error objects, or signed/full request URLs
  in upload warnings or logs.

## Secrets and data

Never commit:

- `.env` (Discord token, Roblox key, role ids),
- `DATA_DIR` contents (uploaded maps, tokens, cached assets), desktop settings,
  generated addons or short-lived OS-temporary tunnel token files,
- logs, `target/`, or a published clone's `.git` directory.

For desktop changes, keep the Roblox key on converter stdin and the named-tunnel
token in a private OS-temporary `--token-file`, never the data folder, arguments,
environments, settings, logs or addons. Child environments strip every
`TUNNEL_*`, `CLOUDFLARE_*` and `CF_*` variable plus `ROBLOX_API_KEY`,
`DISCORD_TOKEN`, `DUCKDNS_TOKEN`, `SECRET_ID` and `SESSION_TOKEN_ID`; tunnel
processes run with `--loglevel info` and an explicit empty config
and no ambient tunnel log/debug configuration. On Unix, directories are `0700`,
files are `0600`, and launchers use `umask 077`; Windows applies current-user-only
DACLs via `icacls`. The Python runtime dependency is hash-pinned and installed
with `--require-hashes --only-binary=:all: --no-cache-dir`. Event redaction is
recursive, and output readers are joined before secret sentinels are cleared so
shutdown echoes are redacted.

Custom data folders get an enforced private nested `.gitignore` (`*`,
`!.gitignore`) and cannot be Git repository roots or contain tracked files;
**Save .lua** refuses Git worktrees. The root `.gitignore` covers `/local-data`,
`/scprp-map-local` and `/.scprp-local`.

Repository-local secrets and data are gitignored, but archives and screenshots
can leak them. See [SECURITY.md](SECURITY.md).

`ROBLOX_CREATOR_GROUP_ID` selects a dedicated Roblox group for bot uploads; the
desktop equivalent is Settings **Roblox creator group ID** or
`local-convert --creator-group-id`. Uploaded assets use only `Model`/`Image`
display names and empty descriptions. Roblox still publicly shows the creator,
and bytes/geometry and asset IDs remain linkable.

## Pull requests

- Keep changes scoped; separate unrelated refactors.
- Explain what was tested, including whether it was checked in game.
- Note anything that is still unverified or needs a live map.
- If a change affects the generated addon, state which SCP:RP behaviour was
  probed (or say that it was not).

## Reporting bugs

Include the command, map size/features, server output (`bot.log`), and whether
the same map works with a previous build. Redact tokens, map IDs if sensitive,
IPs and usernames.

## License

By contributing, you agree that your contributions are licensed under the
project's MIT license (see [LICENSE](LICENSE)).
