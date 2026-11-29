# -*- mode: python ; coding: utf-8 -*-
"""PyInstaller spec for the one-file desktop executables in a GitHub release.

Build (run from the repository root, on the target OS, after staging the bot
asset under ``dist/`` as the release ``build`` job names it):

    pyinstaller --noconfirm --clean \
        --distpath build/desktop --workpath build/pyinstaller \
        --log-level WARN packaging/scprp-map-importer.spec

The result is ``build/desktop/scprp-map-importer`` (``.exe`` on Windows). The
release workflow builds exactly this way in its ``package-desktop`` job, copies
the result to the asset name (``scprp-map-importer-linux-amd64``,
``scprp-map-importer-windows-amd64.exe``), checks that it starts and finds its
bundled bot, and uploads the file.

Platforms
---------
Linux (x86_64) and Windows (x64) only. There is no macOS GUI executable: the
release ships the four ``bot`` binaries and the desktop app's source archive,
and macOS users run the source app (``LOCAL_APP.md``).

What the bundle contains
------------------------
* ``local_app.py`` as a module plus ``tkinterdnd2``; the package ships its own
  PyInstaller hook (``tkinterdnd2/__pyinstaller/hook-tkinterdnd2.py``) that
  selects the tkdnd scripts for the OS, CPU and Tcl building the app. The
  native ``libtkdnd*`` library is added here as a binary from the same folder
  PyInstaller's own hook records, so drag and drop works; if the library cannot
  load, ``local_app`` falls back to click-to-browse.
* The matching Rust ``bot`` asset from ``dist/`` as *data* named ``bot`` (Linux)
  or ``bot.exe`` (Windows): a copy is staged in the build folder under that
  name and bundled at the archive root (`` "." ``). One-file builds extract it
  to ``sys._MEIPASS``, where ``local_app.find_bot`` looks first, so the app
  works out of the box. The dest is ``"."`` and never ``""``: with ``""``
  PyInstaller 6 unpacks the file as a *directory* of that name.
* ``cloudflared`` is NOT bundled. The app already finds it beside the
  executable or on ``PATH``, and users stay on the publisher (Cloudflare);
  bundling an unpinned copy would silently change what runs with the app.
  Without it the app still starts and says what to install.

Script folder vs launch folder
------------------------------
PyInstaller's one-file bootstrap starts the process inside a per-run temporary
folder (``sys._MEIPASS``). Measured with 6.22 on Linux, the working directory
stays where the user launched the executable, so ``local_app``'s Git-worktree
guards, its relative paths and the subprocesses it starts (``bot``,
``cloudflared``) all see the user's folder. The runtime hook
``_runtime_hook_path.py`` only restores ``LD_LIBRARY_PATH`` for those child
processes. It must not touch ``sys.path``: removing the extraction folder from
it made ``pyi_rth_inspect`` (which already ran) and every later import fail,
because the one-file bundle resolves modules there.

``sys.executable`` is the GUI in these builds
---------------------------------------------
``local_app`` starts subprocesses with ``sys.executable`` for its test fakes;
inside a frozen build that is the GUI itself. Release CI therefore only runs
the ``--print-bot`` probe against the built executable, never the unit suite;
GUI behaviour is covered by the source-tree jobs in ``ci.yml``.
"""

import os
import platform
import sys
import tkinter
from pathlib import Path

import tkinterdnd2
from PyInstaller.utils.hooks import collect_data_files

# PyInstaller's own spec global: ``SPECPATH`` is the spec's folder. The visible
# EXE below is placed by PyInstaller under ``--distpath`` itself (named here, so
# arguments cannot leak into dist), and the release reads the file from there.
SPEC_DIR = os.path.abspath(SPECPATH)
ROOT = os.path.dirname(SPEC_DIR)
EXE_NAME = "scprp-map-importer" + (".exe" if sys.platform == "win32" else "")

# --- which bot belongs in this bundle --------------------------------------
# Asset names come from the release `build` job. An unknown platform is a build
# error, and so is a bot staged under the wrong name: a Windows bot inside a
# Linux bundle would start and then fail on every map.
if sys.platform.startswith("linux"):
    BOT_SOURCE_NAME = "bot-linux-amd64"
    BOT_PACKAGE_NAME = "bot"
    BOT_FORMAT = "ELF"
elif sys.platform == "win32":
    BOT_SOURCE_NAME = "bot-windows-amd64.exe"
    BOT_PACKAGE_NAME = "bot.exe"
    BOT_FORMAT = "PE"
else:
    raise SystemExit(f"error: no desktop build is defined for {sys.platform!r}")

BOT_SOURCE = os.path.join(ROOT, "dist", BOT_SOURCE_NAME)
if not os.path.isfile(BOT_SOURCE):
    raise SystemExit(
        f"error: {BOT_SOURCE} is missing; stage the release bot binary there "
        "before building the desktop executable."
    )

with open(BOT_SOURCE, "rb") as handle:
    header = handle.read(2)
FORMAT_MARKERS = {b"\x7fE": "ELF", b"MZ": "PE"}
if FORMAT_MARKERS.get(header) != BOT_FORMAT:
    raise SystemExit(
        f"error: {BOT_SOURCE} is not a {BOT_FORMAT} executable "
        f"(first bytes {header!r}); refusing to bundle another platform's bot."
    )

# --- tkinterdnd2: only the folder this build can load ----------------------
# ``tkinterdnd2/tkdnd/`` ships one folder per OS/CPU (plus ``-tcl9`` variants)
# and the package's hook loads tkdnd from the running Tcl. Bundling every
# folder would add the other platforms' libraries for nothing, so pick with the
# hook's own machine rules and the Tcl major version of the Python doing the
# build. If an unknown combo appears, fall back to the package hook's own
# selection instead of failing the release.
MACHINE = (
    os.environ.get("PROCESSOR_ARCHITECTURE", platform.machine())
    if sys.platform == "win32"
    else platform.machine()
)
PLATFORM_FOLDER = {
    ("linux", "aarch64"): "linux-arm64",
    ("linux", "x86_64"): "linux-x64",
    ("win32", "ARM64"): "win-arm64",
    ("win32", "AMD64"): "win-x64",
    ("win32", "x86"): "win-x86",
}.get((sys.platform, MACHINE))

_package_root = Path(tkinterdnd2.__file__).parent / "tkdnd"
_available = {p.name for p in _package_root.iterdir() if p.is_dir()}
_uses_tcl9 = int(str(tkinter.TclVersion).split(".")[0]) >= 9


def _tkdnd_folder(base: str) -> str:
    if _uses_tcl9 and f"{base}-tcl9" in _available:
        return f"{base}-tcl9"
    return base


if PLATFORM_FOLDER and PLATFORM_FOLDER in _available:
    _folder = _tkdnd_folder(PLATFORM_FOLDER)
    # The Tcl 9 builds are named ``libtcl9tkdnd*``; Windows also ships an import
    # ``.lib`` stub next to the ``.dll``, and only the shared library is loaded.
    _libraries = sorted(
        path
        for path in (_package_root / _folder).glob("*tkdnd*")
        if path.suffix in {".so", ".dll"}
    )
    datas = [
        (source, dest)
        for source, dest in collect_data_files("tkinterdnd2", subdir="tkdnd")
        if os.path.basename(dest) == _folder
    ]
    binaries = [(str(path), f"tkinterdnd2/tkdnd/{_folder}") for path in _libraries]
    if not binaries:
        raise SystemExit(f"error: no tkdnd library in {_package_root / _folder}")
    if not datas:
        raise SystemExit(f"error: no tkdnd scripts collected for {_folder}")
else:
    # Unknown platform: let the package's own PyInstaller hook decide; it adds
    # its datas to the Analysis automatically and warns loudly if it has none.
    datas = []
    binaries = []

# --- the bot, renamed to the name find_bot looks for -----------------------
# A one-file datas tuple cannot rename a source file, so stage a copy named
# ``bot``/``bot.exe`` under the build folder (git-ignored) and bundle that.
# This keeps every packaging artefact out of dist/, which the release job
# uploads and where the bot assets' real names matter. The copy is overwritten
# on every build, so a stale one can never be bundled.
_staging = os.path.join(ROOT, "build", "bundle")
os.makedirs(_staging, exist_ok=True)
BUNDLED_BOT = os.path.join(_staging, BOT_PACKAGE_NAME)
with open(BOT_SOURCE, "rb") as source, open(BUNDLED_BOT, "wb") as target:
    while True:
        chunk = source.read(1024 * 1024)
        if not chunk:
            break
        target.write(chunk)
if sys.platform != "win32":
    os.chmod(BUNDLED_BOT, 0o755)

# Every path here is absolute: PyInstaller resolves relative script paths
# against its dist/work folders and the spec is also run from CI's root.
ENTRY = os.path.join(SPEC_DIR, "run_local_app.py")
if not os.path.isfile(ENTRY):
    raise SystemExit(f"error: {ENTRY} is missing")

a = Analysis(
    [ENTRY],
    pathex=[os.path.join(ROOT, "packaging"), ROOT],
    binaries=binaries,
    # "." puts the bot at the archive root (sys._MEIPASS), beside the app code.
    datas=datas + [(BUNDLED_BOT, ".")],
    hiddenimports=["tkinterdnd2", "tkinterdnd2.TkinterDnD"],
    hookspath=[],
    hooksconfig={},
    runtime_hooks=[os.path.join(SPEC_DIR, "_runtime_hook_path.py")],
    # Deliberately no ``excludes``: dropping ``unittest``/``pydoc`` also drops
    # modules the frozen bootstrap imports (``inspect``), which makes the
    # executable die before ``local_app`` runs. The size is not worth that.
    noarchive=False,
)
pyz = PYZ(a.pure)

# One file: the user downloads a single executable. The bundled bot is unpacked
# to sys._MEIPASS at startup, where find_bot looks for it first.
exe = EXE(
    pyz,
    a.scripts,
    a.binaries,
    a.datas,
    [],
    name=EXE_NAME,
    debug=False,
    bootloader_ignore_signals=False,
    strip=False,
    upx=False,
    console=False,
    disable_windowed_traceback=False,
)
