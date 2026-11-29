# Easy install — SCP:RP Map Importer

The only prerequisite is **Python 3.10 or newer with Tkinter**. Everything else
installs itself on first launch: a private `.venv-local`, the hash-pinned
drag-and-drop helper, the prebuilt bot binary from GitHub Releases (no Rust or
`cargo` needed), and a pinned, checksum-verified `cloudflared`. No token or
secret is needed during installation.

## Windows (PowerShell)

From a PowerShell prompt in the cloned/downloaded repo:

```powershell
powershell -ExecutionPolicy Bypass -File .\packaging\install-windows.ps1
```

This verifies Python/Tkinter, then creates a Desktop shortcut pointing at
`run-local-app.bat` (correct working directory), plus a Start Menu shortcut in
your user's Programs folder. Re-running replaces the shortcuts rather than
duplicating them. Optional switches: `-NoStartMenu` and
`-DesktopPath 'C:\Users\<you>\OneDrive\Desktop'` (useful if Desktop is
redirected and auto-detection misses it).

Windows filenames cannot contain `:`, so the shortcut file is named
`SCP-RP Map Importer.lnk`; its hover description is `SCP:RP Map Importer`.

**Next:** double-click the desktop shortcut.

## macOS (Terminal)

From a Terminal in the cloned/downloaded repo:

```bash
bash packaging/make-macos-app.sh
bash packaging/make-macos-app.sh --install   # also copies the bundle to /Applications
```

Without `--install`, the bundle is left at
`packaging/build/SCP:RP Map Importer.app`. With `--install` it is copied to
`/Applications`, replacing any older copy. Re-running rebuilds/replaces it.

The bundle embeds this repo's absolute path, so run `--install` as the same
user who owns the repo (with write access to `/Applications`) and don't move
the repo afterwards — rebuild after moving it. The app is generated locally
and unsigned; if macOS asks for confirmation, right-click it and choose Open.

**Next:** double-click the app (in `/Applications` or `packaging/build/`).

## Troubleshooting

- Python missing/too old/no Tkinter: install a current python.org release for
  your platform (Windows / macOS installers include Tcl/Tk). Homebrew Python
  needs a Tk package, e.g. `brew install python-tk@3.11`.
- First launch needs internet access to fetch the helper, bot binary and
  cloudflared; later launches reuse what was installed.
- If a shortcut or app ever points at the wrong place, just re-run the
  installer/build script.
