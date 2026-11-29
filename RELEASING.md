# Open the first release from a tag you cut by hand.

A release here is one tag push. `.github/workflows/release.yml` builds the
four bot binaries and the two desktop executables, re-runs CI and the secret
scan against the tag's own tree, and only then publishes. Nothing publishes on
a branch push.

## Why this is manual

The tag is a statement that a build is worth trusting. CI gates the
mechanics, but only a person can say "this is the one". So the tag is pushed
here, deliberately, not by a workflow.

## Cut a release

1. Be certain `main` is the commit you want:

   ```sh
   git fetch origin main
   git status --short           # must be empty
   git log --oneline -1 origin/main
   ```

2. Confirm the gates are green **on that commit** (the release workflow runs
   them again on the tag, but failing here is cheaper):

   ```sh
   cargo test --workspace --locked --offline
   cargo clippy --workspace --all-targets --locked --offline -- -D warnings
   python3 -m black --check local_app.py tests/test_local_app.py
   ```

3. Tag and push the tag:

   ```sh
   git tag -a v1.0.0 -m "scprp-map-importer 1.0.0"
   git push origin v1.0.0
   ```

4. Watch the run, then check the release page:

   ```sh
   gh run watch --repo hello29384/scprp-map-importer
   gh release view v1.0.0 --repo hello29384/scprp-map-importer
   ```

## What the release contains

The release ships the app and nothing else. Both files are the desktop app as
an **openable program**: one PyInstaller file per platform with Python, Tk and
the matching bot binary bundled, so it runs without a Python install, Rust or a
second download. Double-click it; on Linux make it executable first
(`chmod +x scprp-map-importer-linux-amd64`).

- `scprp-map-importer-linux-amd64`
- `scprp-map-importer-windows-amd64.exe`
- `checksums.txt` covering both.

The `bot-*` binaries and the `local-app-*.tar.gz`/`.zip` source archives are
still built by the workflow as artifacts, but they are not attached: the bot is
already inside each executable, and offering both invited the question of which
file to download. Anyone wanting the converter on its own, or the source, can
build it from the repository.

There is no macOS executable; macOS users run the app from source.

### Desktop executables: what to know

- They are built by `package-desktop` (`ubuntu-latest` and `windows-latest`)
  from `packaging/scprp-map-importer.spec`, after the same-commit CI and secret
  scan, and each build must prove it finds its bundled bot
  (`<executable> --print-bot` prints `bot: bot` / `bot: bot.exe`).
- They are **not code-signed**. Windows SmartScreen may warn the first time;
  choose "More info" then "Run anyway" if you trust the checksum in
  `checksums.txt`. Antivirus heuristics sometimes flag unsigned PyInstaller
  executables; compare the SHA-256 with `checksums.txt` before deciding.
- The first launch unpacks the bundle to a temporary folder, so startup takes a
  moment and needs a few hundred MB of free space there. Data, settings and
  maps still go to the app's usual private folder, never next to the
  executable.
- `cloudflared` is **not** bundled: install it separately (see
  `LOCAL_APP.md`), or the app reports it as missing.
- To run a different bot, start the app with `--bot <path>`; otherwise it uses
  the bot bundled with that release.
- `--print-bot` is the only command-line mode the release checks. GUI
  behaviour is tested from source in `ci.yml`, not against the packed file.
- There is no macOS executable: only Linux and Windows get a packed program, and
  macOS users run the app from source in the repository.

## If the workflow fails

The release job needs `build`, `package-desktop`, `verify` (CI) and
`verify-secrets` to pass first. On failure nothing is published, so fixing the
problem and moving the tag is safe:

```sh
git tag -d v1.0.0
git push origin :refs/tags/v1.0.0
# fix, commit, then tag again
```

Never delete a tag you have already published without telling users: the
release page and any downloaded checksums reference it.

## Building on a machine without GitHub Actions

Actions is disabled on this repository (billing), so a release is built and
attached from a working machine. These are the steps that replace the
`build` job; each one refuses rather than half-finishing.

### The Windows bot, cross-built on Linux

The Windows bot is normally built on `windows-latest`. A Linux host can produce
the same `bot.exe` without root by unpacking Fedora's mingw64 toolchain into a
private directory. `ring` (used by rustls) needs a C compiler for the target,
so `CC`/`AR` matter as much as the linker:

    dnf download --destdir /tmp/mingw/rpm --resolve \
      mingw64-gcc mingw64-binutils mingw64-crt mingw64-headers \
      mingw64-libgcc mingw64-winpthreads mingw64-winpthreads-static
    mkdir -p ~/.local/mingw-cross/sysroot
    for f in /tmp/mingw/rpm/*.rpm; do
      rpm2cpio "$f" | (cd ~/.local/mingw-cross/sysroot && cpio -idm --quiet)
    done

    rustup target add x86_64-pc-windows-gnu
    export PATH="$HOME/.local/mingw-cross/sysroot/usr/bin:$PATH"
    export CC_x86_64_pc_windows_gnu=x86_64-w64-mingw32-gcc
    export AR_x86_64_pc_windows_gnu=x86_64-w64-mingw32-ar
    export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc
    cargo build --release --locked -p bot --target x86_64-pc-windows-gnu
    install -m 0644 target/x86_64-pc-windows-gnu/release/bot.exe \
      dist/bot-windows-amd64.exe

The extracted gcc finds its own sysroot relative to `bin/`, so no `--sysroot`
flag or wrapper script is needed, and no `.cargo/config.toml` is committed: a
machine-specific toolchain path does not belong in the repository. The binary
imports only Windows system DLLs, so no mingw runtime DLL ships beside it.

### The desktop app

The Linux executable is `packaging/scprp-map-importer.spec` run by a Linux
PyInstaller; the Windows executable is the same spec run by a Windows Python
under Wine, with `dist/bot-windows-amd64.exe` staged first. The spec refuses to
bundle another platform's bot, so a stale `dist/` cannot produce a mislabelled
release.

### The desktop app source

    scripts/package_source.sh v1.0.0

Reproduces the `package-desktop-source` step locally: same file list, same
exclusions, same archive names. It refuses a dirty tree or a tag that is not
`HEAD`, because the archive exists so people can read exactly what runs.

### Attaching

    gh release create v1.0.0 --repo <owner>/<repo> --title ... --notes ... \
      <assets...>

Then download your own assets back, check `sha256sum -c checksums.txt`, and run
each executable's `--print-bot`; a release is not finished until the *published*
files have been run.
