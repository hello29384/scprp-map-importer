#!/usr/bin/env python3
"""Simple local SCP:RP map importer.

Drop a Roblox place file and the app converts it, then publishes it through
Cloudflare, a manually configured public URL, or an SCP:RP node, and shows the
ready-to-paste addon script. Advanced options live in Settings.

The Roblox API key is held in memory and passed to the converter over stdin.
A named-tunnel connector token is held in memory and passed to cloudflared
through a private temporary token file. Node activation is automatic: a random
install id and the resulting session token live in private files in the data
folder. An optional one-time code is prompted for only when an operator asks
for an access upgrade, and is never persisted. No secret is placed in an
argument, child environment, settings file, log, event, or generated addon.
"""

from __future__ import annotations

import argparse
import csv
import getpass
import hashlib
import json
import os
import queue
import re
import secrets
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import tkinter as tk
import urllib.error
import urllib.request
from contextlib import contextmanager

if os.name == "nt":  # pragma: no cover - exercised on Windows builds only
    import msvcrt
else:
    import fcntl

from dataclasses import dataclass, field
from datetime import datetime
from functools import lru_cache
from pathlib import Path
from tkinter import filedialog, messagebox, simpledialog, ttk
from typing import Any, Callable, Iterator, Sequence
from urllib.parse import quote, urljoin, urlsplit

try:
    from tkinterdnd2 import DND_FILES

    DND_AVAILABLE = True
except ImportError:  # click-to-browse still works in minimal Python installs
    DND_FILES = None
    DND_AVAILABLE = False

SUPPORTED_EXTENSIONS = {".rbxl", ".rbxlx", ".rbxm", ".rbxmx"}
MAX_MAP_ALIAS_LENGTH = 80
RECONVERT_SOURCE_RE = re.compile(r"[A-Za-z0-9_-]{1,128}\Z")
REMOVE_TEXT_HELP = (
    "Checked: leave sign text out of the addon. Unchecked: opt into the newer "
    "signs backend and keep sign text; with an older local bot that cannot "
    "request signs, the text is kept as before."
)
TUNNEL_URL_RE = re.compile(r"https://[a-z0-9-]+\.trycloudflare\.com", re.IGNORECASE)
# The in-game command reference. The loader registers ten `:addoncommands`
# buttons (the combined load/resume button plus one per action). Whether a real
# host exposes every registration is unverified — it may keep only one command
# or overwrite earlier ones — so the original button's typed actions and the
# `!map...` chat commands (hosts with the undocumented `chatted` event) remain
# as fallbacks. `Map: go to map` is the only control whose purpose needs a
# map id; without one it falls back to the loaded map's current placement.
ADDON_COMMANDS = (
    (
        "Addon panel",
        ":addoncommands",
        "Opens the Map: buttons SCP:RP created for this addon. Ten are "
        "registered; the individual ones are listed below.",
    ),
    (
        "Load or resume button",
        "Map: load/resume",
        "Starts or continues the map. Also accepts a typed action: status, "
        "stop, clear, goto <id>, here, original, debug, diagnose, ungroup.",
    ),
    (
        "Status button",
        "Map: status",
        "Load progress as a percentage (0-100); 0 when no map is loaded.",
    ),
    (
        "Stop button",
        "Map: stop",
        "Stop the current load. Progress is kept for a resume.",
    ),
    (
        "Clear button",
        "Map: clear",
        "Remove the loaded map from the game.",
    ),
    (
        "Go to map button",
        "Map: go to map",
        "Teleport using the map id from the Maps tab. With no id it falls "
        "back to the loaded map's current placement; no other button needs an "
        "argument.",
    ),
    (
        "Place here button",
        "Map: place here",
        "Move the next load's origin to the player.",
    ),
    (
        "Original position button",
        "Map: original position",
        "Restore the map's authored origin before the next load.",
    ),
    (
        "Debug button",
        "Map: debug",
        "Raw counters, shown in the addon error window. Numbers are spelled "
        "a-j for 0-9 because chat filtering blanks digits.",
    ),
    (
        "Diagnose button",
        "Map: diagnose",
        "Reports http, jsonDecode, task.spawn and a manifest probe in the "
        "Server Addons error window.",
    ),
    (
        "Ungroup button",
        "Map: ungroup",
        "Ungroup the map model after it has loaded.",
    ),
    (
        "Typed actions",
        "/command map <action>",
        "load, status, stop, clear, goto <id>, here, original, debug, ungroup,"
        " diagnose. Same as the chat commands below.",
    ),
    (
        "Load or resume (chat)",
        "!mapload",
        "Start the map, or continue where a stopped load left off.",
    ),
    (
        "Status (chat)",
        "!mapstatus",
        "Load progress as a percentage (0-100); 0 when no map is loaded.",
    ),
    (
        "Stop (chat)",
        "!mapstop",
        "Stop the current load. Progress is kept for a resume.",
    ),
    ("Clear (chat)", "!mapclear", "Remove the loaded map from the game."),
    (
        "Teleport (chat)",
        "!mapgoto <id>",
        "Move to a map by id from the Maps tab; without an id, go to the "
        "loaded map's current placement (the !maphere target if one was set).",
    ),
    ("Here (chat)", "!maphere", "Move the load origin to the player."),
    (
        "Original (chat)",
        "!maporiginal",
        "Restore the map's authored origin before the next load.",
    ),
    (
        "Diagnose (console)",
        "/command map diagnose",
        "Reports http, jsonDecode, task.spawn and a manifest probe in the "
        "Server Addons error window.",
    ),
    (
        "Debug (chat)",
        "!mapdebug",
        "Raw counters, shown in the addon error window. Numbers are spelled "
        "a-j for 0-9 because chat filtering blanks digits.",
    ),
    ("Ungroup (chat)", "!mapungroup", "Ungroup the map model after it has loaded."),
)
PROVIDER_CLOUDFLARE = "Cloudflare quick tunnel"
PROVIDER_NAMED = "Cloudflare named tunnel"
PROVIDER_MANUAL = "Public URL / DuckDNS"
PROVIDER_NODE = "SCP:RP Node"
# A fresh install ships with this node already configured, so the first map can
# be converted without the user adding anything. The operator's Roblox API key
# lives on that server, never on the client. Users can add or replace nodes in
# Settings, or switch to a local provider entirely.
DEFAULT_NODE_URL = "https://hotfemboybaddies.duckdns.org"
DEFAULT_NODE_NAME = "SCP:RP Node"
NO_NODE_CONFIGURED = "Add a node in Settings (name and URL) before publishing."
# The key is an advanced opt-in, shown only for a local provider with its own
# checkbox on. Local conversion without a key still works, only degraded.
ADVANCED_KEY_LABEL = "Use my own Roblox API key for local conversion (advanced)"
ADVANCED_KEY_HELP = (
    "Local conversion without a key still works: unions and terrain fall back "
    "to boxes and blocks. The node does the asset uploads with its own key, so "
    "your key stays on this PC."
)
# Legacy single-node files are read once and migrated into the keyed stores.
NODE_SESSION_FILENAME = "node_session.json"
NODE_INSTALL_FILENAME = "node_install.json"
NODE_SESSIONS_FILENAME = "node_sessions.json"
NODE_INSTALLS_FILENAME = "node_installs.json"
NODE_STORE_VERSION = 1
NODE_ACTIVATE_TIMEOUT = 15.0
NODE_MANAGE_TIMEOUT = 15.0
NODE_IMPORT_TIMEOUT = 900.0  # big maps can take 6-8 minutes of Roblox uploads
NODE_POLL_INTERVAL = 0.7
NODE_JOB_MAX_ATTEMPTS = 5
NODE_JOB_WAIT_PER_POSITION = 30
NODE_NOT_FOUND_MESSAGE = "The requested map was not found on the node."
NODE_ADDON_ERROR_MESSAGE = "Could not fetch the addon from the node."
NODE_JOB_FAILED_MESSAGE = "The node could not finish converting the map."
NODE_BUSY_MESSAGE = "The node is busy or rate-limited. Try again shortly."
NODE_EXPIRY_SKEW = 30.0
MAX_NODE_IMPORT_BYTES = 100 * 1024 * 1024
# A node response is bounded independently of the map upload limit: a hostile
# or broken node must not be able to exhaust the app's memory with JSON/errors.
MAX_NODE_RESPONSE_BYTES = 32 * 1024 * 1024
NODE_RESPONSE_TOO_LARGE_MESSAGE = "The node returned an unexpectedly large response."
NODE_CROSS_ORIGIN_REDIRECT_MESSAGE = (
    "The node redirected to another site; credentials were not sent."
)
NODE_MAP_ID_MESSAGE = "That map id cannot be used safely."
DONATION_BTC_ADDRESS = "bc1q5jpctu3pueeaawel69r23r4dd90t5ew8n5swpe"
DONATION_TEXT = f"₿  Support us by donating at: {DONATION_BTC_ADDRESS}"
# Addon size is informational only. Very large scripts can be unreliable to
# paste into Roblox Studio; point at the Save button without blocking the run.
LARGE_SCRIPT_BYTES = 200 * 1024
LARGE_SCRIPT_HINT = "Large script — copy from the Save button if pasting fails."

# Dark palette shared by the main window and Settings.
BG = "#1e1e1e"
SURFACE = "#252526"
SURFACE_ALT = "#2d2d30"
BORDER = "#3c3c3c"
FG = "#f0f0f0"
MUTED = "#a0a0a0"
ACCENT = "#0e639c"
SELECT = "#264f78"
ERROR = "#f48771"
SUCCESS = "#89d185"


def _load_dnd(root: tk.Tk) -> bool:
    """Load native tkdnd after Tk exists, falling back to click-to-browse."""
    if not DND_AVAILABLE:
        return False
    try:
        from tkinterdnd2.TkinterDnD import _require

        _require(root)
    except (ImportError, RuntimeError, tk.TclError):
        return False
    return True


def _release_tk_variables(owner: object) -> None:
    """Prevent Tcl Variable finalizers from running later on worker threads."""
    for value in list(vars(owner).values()):
        if not isinstance(value, tk.Variable) or value._tk is None:
            continue
        try:
            for command in value._tclCommands or ():
                value._tk.deletecommand(command)
            value._tk.globalunsetvar(value._name)
        except tk.TclError:
            pass
        finally:
            value._tclCommands = None
            value._tk = None


def _dark_title_bar(window: tk.Tk) -> None:
    """Use the Windows dark title bar when DWM is available."""
    if sys.platform != "win32":
        return
    try:
        import ctypes
        from ctypes import wintypes

        user32 = ctypes.windll.user32
        dwmapi = ctypes.windll.dwmapi
        user32.GetParent.argtypes = [wintypes.HWND]
        user32.GetParent.restype = wintypes.HWND
        dwmapi.DwmSetWindowAttribute.argtypes = [
            wintypes.HWND,
            wintypes.DWORD,
            ctypes.c_void_p,
            wintypes.DWORD,
        ]
        dwmapi.DwmSetWindowAttribute.restype = ctypes.HRESULT
        hwnd = user32.GetParent(wintypes.HWND(window.winfo_id()))
        value = ctypes.c_int(2)  # DWMWA_USE_IMMERSIVE_DARK_MODE
        dwmapi.DwmSetWindowAttribute(
            hwnd, 20, ctypes.byref(value), ctypes.sizeof(value)
        )
    except (AttributeError, OSError, ValueError):
        pass


def apply_dark_theme(window: tk.Tk) -> ttk.Style:
    """Configure Tk's portable ``clam`` theme with a complete dark palette."""
    window.configure(background=BG)
    window.option_add("*TCombobox*Listbox.background", SURFACE_ALT)
    window.option_add("*TCombobox*Listbox.foreground", FG)
    window.option_add("*TCombobox*Listbox.selectBackground", ACCENT)
    window.option_add("*TCombobox*Listbox.selectForeground", FG)
    style = ttk.Style(window)
    style.theme_use("clam")
    style.configure(
        ".",
        background=BG,
        foreground=FG,
        bordercolor=BORDER,
        darkcolor=BG,
        lightcolor=SURFACE_ALT,
    )
    style.configure("TFrame", background=BG)
    style.configure("TLabel", background=BG, foreground=FG)
    style.configure("Muted.TLabel", background=BG, foreground=MUTED)
    style.configure("Title.TLabel", background=BG, foreground=FG)
    # Treeviews (Settings nodes, the Commands tab) otherwise fall back to the
    # clam default, which paints a light body under dark row text.
    style.configure(
        "Treeview",
        background=SURFACE,
        fieldbackground=SURFACE,
        foreground=FG,
        bordercolor=BORDER,
        lightcolor=BORDER,
        darkcolor=BORDER,
    )
    style.map(
        "Treeview",
        background=[("selected", ACCENT)],
        foreground=[("selected", "#101014")],
    )
    style.configure(
        "Treeview.Heading",
        background=SURFACE_ALT,
        foreground=FG,
        bordercolor=BORDER,
        lightcolor=SURFACE_ALT,
        darkcolor=SURFACE_ALT,
    )
    style.configure("Drop.TLabel", background=SURFACE, foreground=FG)
    style.configure(
        "TButton",
        background=SURFACE_ALT,
        foreground=FG,
        bordercolor=BORDER,
        lightcolor=SURFACE_ALT,
        darkcolor=SURFACE_ALT,
        focuscolor=ACCENT,
        padding=(10, 6),
    )
    style.map(
        "TButton",
        background=[("active", "#3e3e42"), ("disabled", "#29292c")],
        foreground=[("disabled", MUTED)],
    )
    style.configure(
        "TEntry",
        fieldbackground=SURFACE_ALT,
        foreground=FG,
        insertcolor=FG,
        bordercolor=BORDER,
        lightcolor=BORDER,
        darkcolor=BORDER,
    )
    style.map(
        "TEntry",
        fieldbackground=[("disabled", SURFACE)],
        foreground=[("disabled", MUTED)],
    )
    style.configure(
        "TCombobox",
        fieldbackground=SURFACE_ALT,
        background=SURFACE_ALT,
        foreground=FG,
        arrowcolor=FG,
        bordercolor=BORDER,
        lightcolor=BORDER,
        darkcolor=BORDER,
    )
    style.map(
        "TCombobox",
        fieldbackground=[("readonly", SURFACE_ALT), ("disabled", SURFACE)],
        foreground=[("readonly", FG), ("disabled", MUTED)],
        arrowcolor=[("readonly", FG), ("disabled", MUTED)],
    )
    style.configure(
        "TCheckbutton",
        background=BG,
        foreground=FG,
        indicatorcolor=SURFACE_ALT,
        selectcolor=SURFACE_ALT,
        bordercolor=BORDER,
    )
    style.map("TCheckbutton", indicatorcolor=[("disabled", SURFACE)])
    style.configure(
        "TNotebook",
        background=BG,
        bordercolor=BORDER,
        lightcolor=BG,
        darkcolor=BG,
        tabmargins=(2, 2, 2, 0),
    )
    style.configure(
        "TNotebook.Tab",
        background=SURFACE_ALT,
        foreground=MUTED,
        bordercolor=BORDER,
        padding=(12, 7),
    )
    style.map(
        "TNotebook.Tab",
        background=[("selected", BG)],
        foreground=[("selected", FG)],
    )
    style.configure(
        "TScrollbar",
        background=SURFACE_ALT,
        troughcolor=BG,
        bordercolor=BORDER,
        arrowcolor=FG,
        lightcolor=SURFACE_ALT,
        darkcolor=SURFACE_ALT,
    )
    style.map("TScrollbar", background=[("active", "#45454a")])
    style.configure(
        "TProgressbar",
        background=ACCENT,
        troughcolor=SURFACE_ALT,
        bordercolor=BORDER,
        lightcolor=ACCENT,
        darkcolor=ACCENT,
    )
    style.configure("TLabelframe", background=BG, bordercolor=BORDER)
    style.configure("TLabelframe.Label", background=BG, foreground=FG)
    return style


class SelectableLabel(tk.Text):
    """A read-only Text widget that looks like a label but can be selected and copied."""

    def __init__(
        self,
        master: tk.Misc,
        *,
        text: str = "",
        textvariable: tk.StringVar | None = None,
        muted: bool = False,
        wraplength: int = 0,
        height: int = 1,
        font: tuple[str, ...] | None = None,
        accent_prefix: str = "",
        **kwargs: object,
    ) -> None:
        foreground = MUTED if muted else FG
        super().__init__(
            master,
            height=height,
            wrap="word" if wraplength else "none",
            background=BG,
            foreground=foreground,
            insertbackground=foreground,
            selectbackground=SELECT,
            selectforeground=FG,
            relief="flat",
            borderwidth=0,
            highlightthickness=0,
            font=font or ("TkDefaultFont", 10),
            spacing1=0,
            spacing3=0,
            **kwargs,
        )
        self._variable = textvariable
        self._accent_prefix = accent_prefix
        self.tag_configure("accent", foreground="#f7931a")
        if textvariable is not None:
            textvariable.trace_add("write", lambda *_: self._sync())
            self._sync()
        elif text:
            self._set_text(text)
        self.configure(state="disabled")

    def _set_text(self, value: str) -> None:
        self.configure(state="normal")
        self.delete("1.0", "end")
        if self._accent_prefix and value.startswith(self._accent_prefix):
            self.insert("1.0", self._accent_prefix, "accent")
            self.insert("end", value[len(self._accent_prefix) :])
        else:
            self.insert("1.0", value)
        self.configure(state="disabled")

    def _sync(self) -> None:
        self._set_text(str(self._variable.get()) if self._variable is not None else "")


class WorkflowError(RuntimeError):
    """An error suitable for showing to the desktop user."""


class WorkflowCancelled(WorkflowError):
    """The user asked the workflow to stop."""


class NodeUnauthorized(WorkflowError):
    """The node rejected an activation credential or a session token."""


class NodeUnsupported(WorkflowError):
    """The node does not implement this endpoint; callers may fall back."""


class NodeBusy(WorkflowError):
    """The node is rate-limited; ``retry_after`` comes from Retry-After."""

    def __init__(self, retry_after: int) -> None:
        super().__init__(NODE_BUSY_MESSAGE)
        self.retry_after = retry_after


def normalize_public_url(value: str) -> str:
    value = value.strip()
    if not value:
        raise WorkflowError("Enter a public HTTPS URL.")
    try:
        parsed = urlsplit(value)
        port = parsed.port
    except ValueError as exc:
        raise WorkflowError(f"Invalid public URL: {exc}") from exc
    if parsed.scheme not in {"https", "http"}:
        raise WorkflowError("The public URL must use HTTPS.")
    if not parsed.hostname:
        raise WorkflowError("The public URL must include a hostname.")
    if parsed.username is not None or parsed.password is not None:
        raise WorkflowError("The public URL must not contain credentials.")
    if parsed.query or parsed.fragment or "?" in value or "#" in value:
        raise WorkflowError(
            "The public URL must not contain a query string or fragment."
        )
    if port is not None and not 1 <= port <= 65535:
        raise WorkflowError("The public URL has an invalid port.")
    if parsed.scheme == "http" and parsed.hostname not in {
        "localhost",
        "127.0.0.1",
        "::1",
    }:
        raise WorkflowError("Public HTTP URLs are not supported; use HTTPS.")
    return value.rstrip("/")


def default_data_dir() -> Path:
    if sys.platform.startswith("win"):
        base = Path(os.environ.get("LOCALAPPDATA") or Path.home() / "AppData" / "Local")
    elif sys.platform == "darwin":
        base = Path.home() / "Library" / "Application Support"
    else:
        base = Path(os.environ.get("XDG_DATA_HOME") or Path.home() / ".local" / "share")
    return base / "scprp-map-local"


def settings_path() -> Path:
    return default_data_dir() / "settings.json"


@lru_cache(maxsize=1)
def windows_user_sid() -> str:
    system_root = Path(os.environ.get("SystemRoot", r"C:\Windows")) / "System32"
    result = subprocess.run(
        [str(system_root / "whoami.exe"), "/user", "/fo", "csv", "/nh"],
        capture_output=True,
        text=True,
        env=child_environment(),
        creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
        check=True,
    )
    rows = list(csv.reader(result.stdout.splitlines()))
    # `whoami /user /fo csv /nh` prints "<user>","<sid>" — the SID is the
    # second column, so scan the whole row rather than assuming the first cell.
    for row in rows:
        for cell in row:
            value = cell.strip()
            if value.startswith("S-1-"):
                return value
    raise OSError("could not determine the current Windows user SID")


def restrict_private_path(path: Path) -> None:
    """Give only the current Windows user access; Unix uses mode bits elsewhere."""
    if os.name != "nt":
        return
    system_root = Path(os.environ.get("SystemRoot", r"C:\Windows")) / "System32"
    permissions = "(OI)(CI)F" if path.is_dir() else "F"
    result = subprocess.run(
        [
            str(system_root / "icacls.exe"),
            str(path),
            "/inheritance:r",
            "/grant:r",
            f"*{windows_user_sid()}:{permissions}",
        ],
        capture_output=True,
        text=True,
        env=child_environment(),
        creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
    )
    if result.returncode != 0:
        raise OSError("could not restrict Windows permissions to the current user")


def ensure_private_dir(path: Path) -> None:
    """Create a user-private directory and tighten an existing one."""
    path.mkdir(parents=True, exist_ok=True, mode=0o700)
    if os.name != "nt":
        path.chmod(0o700)
    else:
        restrict_private_path(path)


def find_git_root(path: Path) -> Path | None:
    current = path.resolve()
    if current.is_file():
        current = current.parent
    for candidate in (current, *current.parents):
        if (candidate / ".git").exists():
            return candidate
    return None


DATA_IGNORE_RULES = ("*", "!.gitignore")


def gitignore_protection_is_terminal(text: str) -> bool:
    """True when the private-data rules are the last effective rules in ``text``.

    Git uses the final matching pattern, so an earlier ``*`` does not protect
    the folder when a later negation re-includes a token or addon file.
    """
    meaningful: list[str] = []
    for line in text.splitlines():
        stripped = line.strip()
        if stripped and not stripped.startswith("#"):
            meaningful.append(stripped)
    return meaningful[-len(DATA_IGNORE_RULES) :] == list(DATA_IGNORE_RULES)


def prepare_data_dir(path: Path) -> None:
    """Keep map tokens out of git even when a custom data folder is in a worktree."""
    path = path.resolve()
    if (path / ".git").exists():
        raise WorkflowError("The data folder must not be a Git repository root.")
    # Validate the whole repository condition before touching the folder. A
    # rejected directory must keep its contents, modes and .gitignore exactly
    # as the user left them.
    git_root = find_git_root(path)
    if git_root is not None:
        relative = path.relative_to(git_root).as_posix()
        try:
            result = subprocess.run(
                ["git", "-C", str(git_root), "ls-files", "--", relative],
                capture_output=True,
                text=True,
                env=child_environment(),
                creationflags=(
                    getattr(subprocess, "CREATE_NO_WINDOW", 0) if os.name == "nt" else 0
                ),
            )
        except OSError as exc:
            raise WorkflowError(
                "Could not verify that the data folder is untracked by Git."
            ) from exc
        if result.returncode != 0 or result.stdout.strip():
            raise WorkflowError(
                "The data folder contains Git-tracked files; choose a different folder."
            )
    ensure_private_dir(path)
    ignore = path / ".gitignore"
    if ignore.exists():
        try:
            existing = ignore.read_text(encoding="utf-8")
        except (OSError, UnicodeError) as exc:
            # Never replace a file we cannot read: that could destroy the
            # user's rules, and silently dropping them is not safe either.
            raise WorkflowError(
                "Could not read the data folder's .gitignore; refusing to change it."
            ) from exc
    else:
        existing = ""
    # Preserve any rules the user already has. Append the protective rules
    # only when they are not already terminal, so later negations cannot
    # re-include secrets and we do not append them again on every run.
    if not gitignore_protection_is_terminal(existing):
        separator = "" if not existing or existing.endswith("\n") else "\n"
        write_private_file(
            ignore, existing + separator + "\n".join(DATA_IGNORE_RULES) + "\n"
        )


def list_local_maps(data_dir: Path) -> list[dict[str, object]]:
    """Discover previously published maps under ``data_dir/maps/<id>/meta.json``."""
    root = Path(data_dir).expanduser()
    maps_dir = root / "maps"
    result: list[dict[str, object]] = []
    if not maps_dir.is_dir():
        return result
    for child in sorted(maps_dir.iterdir()):
        meta_path = child / "meta.json"
        if not meta_path.is_file():
            continue
        try:
            meta = json.loads(meta_path.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            continue
        if not isinstance(meta, dict) or not meta.get("id"):
            continue
        try:
            modified = meta_path.stat().st_mtime
        except OSError:
            modified = 0.0
        entry = dict(meta)
        entry["_modified"] = modified
        entry["_path"] = str(child)
        result.append(entry)
    result.sort(key=lambda m: float(m.get("_modified", 0.0)), reverse=True)
    return result


def write_private_file(path: Path, content: str) -> None:
    """Atomically write a credential-bearing file with user-only permissions."""
    path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    descriptor, temporary = tempfile.mkstemp(prefix=f".{path.name}.", dir=path.parent)
    temporary_path = Path(temporary)
    try:
        if os.name != "nt":
            os.fchmod(descriptor, 0o600)
        else:
            restrict_private_path(temporary_path)
        with os.fdopen(descriptor, "w", encoding="utf-8") as handle:
            handle.write(content)
            handle.flush()
            os.fsync(handle.fileno())
        temporary_path.replace(path)
        if os.name != "nt":
            path.chmod(0o600)
        else:
            restrict_private_path(path)
    finally:
        try:
            temporary_path.unlink()
        except FileNotFoundError:
            pass


TOKEN_TEMP_PREFIX = "scprp-cf-token-"
TOKEN_ACTIVE_FILENAME = ".active"


def private_owner_marker() -> str:
    return windows_user_sid() if os.name == "nt" else str(os.getuid())


def _lock_token_file(descriptor: int, *, exclusive: bool) -> None:
    """Take (or probe) the liveness lock held for a token directory's lifetime."""
    if os.name == "nt":  # pragma: no cover - exercised on Windows builds only
        msvcrt.locking(descriptor, msvcrt.LK_NBLCK if exclusive else msvcrt.LK_UNLCK, 1)
    else:
        fcntl.flock(
            descriptor,
            fcntl.LOCK_EX | fcntl.LOCK_NB if exclusive else fcntl.LOCK_UN,
        )


def _acquire_token_directory_lock(path: Path) -> int:
    """Hold an exclusive lock on ``.active`` until the caller releases it."""
    descriptor = os.open(path, os.O_CREAT | os.O_RDWR, 0o600)
    try:
        if os.fstat(descriptor).st_size == 0:
            os.write(descriptor, b"1")
        if os.name != "nt":
            os.fchmod(descriptor, 0o600)
        else:  # pragma: no cover - exercised on Windows builds only
            restrict_private_path(path)
        _lock_token_file(descriptor, exclusive=True)
    except BaseException:
        os.close(descriptor)
        raise
    return descriptor


def _release_token_directory_lock(descriptor: int) -> None:
    try:
        _lock_token_file(descriptor, exclusive=False)
    except OSError:
        pass
    os.close(descriptor)


def _try_lock_token_directory(active: Path) -> int | None:
    """Return an fd holding the lock, or None if a live instance holds it.

    Probing never creates or rewrites the marker, so a rejected directory is
    left untouched (including its mtime). The caller keeps the returned fd
    open across deletion so no other cleaner can claim the directory in the
    gap between the liveness check and rmtree.
    """
    try:
        descriptor = os.open(active, os.O_RDWR)  # no O_CREAT: never mutate here
    except OSError:
        return None
    try:
        _lock_token_file(descriptor, exclusive=True)
    except OSError:
        os.close(descriptor)
        return None
    return descriptor


def cleanup_stale_token_directories() -> None:
    """Remove old token dirs that are ours *and* not held by a live instance.

    Age and owner alone are not enough: a still-running app can keep a tunnel
    token directory for hours. The ``.active`` lock distinguishes that live
    directory from one left behind by a crash.
    """
    cutoff = time.time() - 3600.0
    owner = private_owner_marker()
    for path in Path(tempfile.gettempdir()).glob(f"{TOKEN_TEMP_PREFIX}*"):
        try:
            if path.is_symlink() or not path.is_dir() or path.stat().st_mtime >= cutoff:
                continue
            if (path / ".owner").read_text(encoding="utf-8").strip() != owner:
                continue
            active = path / TOKEN_ACTIVE_FILENAME
            descriptor = _try_lock_token_directory(active)
            if descriptor is None and active.exists():
                continue  # a live instance holds the marker
            try:
                if os.name == "nt" and descriptor is not None:
                    # Windows refuses to delete a file that still has an open
                    # handle; its open marker alone already blocks deletion.
                    _release_token_directory_lock(descriptor)
                    descriptor = None
                shutil.rmtree(path)
            finally:
                if descriptor is not None:
                    _release_token_directory_lock(descriptor)
        except (OSError, UnicodeError):
            continue


@contextmanager
def private_token_directory() -> Iterator[Path]:
    cleanup_stale_token_directories()
    with tempfile.TemporaryDirectory(prefix=TOKEN_TEMP_PREFIX) as temporary:
        path = Path(temporary)
        ensure_private_dir(path)
        write_private_file(path / ".owner", private_owner_marker())
        descriptor = _acquire_token_directory_lock(path / TOKEN_ACTIVE_FILENAME)
        try:
            yield path
        finally:
            _release_token_directory_lock(descriptor)


def default_nodes() -> list[dict[str, str]]:
    """The node a fresh install ships with. Empty only if no URL is built in."""
    if not DEFAULT_NODE_URL:
        return []
    return [{"name": DEFAULT_NODE_NAME, "url": DEFAULT_NODE_URL}]


def parse_node_entries(value: object, *, strict: bool = False) -> list[dict[str, str]]:
    """Validate node name/URL pairs; strict mode reports the first problem."""
    if not isinstance(value, list):
        if strict:
            raise WorkflowError("Add at least one node.")
        return default_nodes()
    nodes: list[dict[str, str]] = []
    names: set[str] = set()
    urls: set[str] = set()
    for item in value:
        if not isinstance(item, dict):
            if strict:
                raise WorkflowError("Each node needs a name and a URL.")
            continue
        name = str(item.get("name") or "").strip()
        raw_url = str(item.get("url") or "").strip()
        if not name or not raw_url:
            if strict:
                raise WorkflowError("Enter a name and URL for every node.")
            continue
        try:
            url = normalize_node_url(raw_url)
        except WorkflowError:
            if strict:
                raise
            continue
        name_key = name.casefold()
        url_key = url.casefold()
        if name_key in names:
            if strict:
                raise WorkflowError(f"The node name '{name}' is already used.")
            continue
        if url_key in urls:
            if strict:
                raise WorkflowError("That node URL is already used.")
            continue
        names.add(name_key)
        urls.add(url_key)
        nodes.append({"name": name, "url": url})
    if not nodes:
        if strict:
            raise WorkflowError("Keep at least one node.")
        return []
    return nodes


def find_node(nodes: Sequence[dict[str, str]], name: str) -> dict[str, str] | None:
    for node in nodes:
        if node.get("name") == name:
            return node
    return None


@dataclass
class AppSettings:
    root: str = ""
    provider: str = PROVIDER_NODE
    public_url: str = ""
    cloudflared_path: str = ""
    port: int = 0  # 0 lets Rust choose a free loopback port
    data_dir: str = ""
    creator_group_id: str = ""
    nodes: list[dict[str, str]] = field(default_factory=default_nodes)
    active_node: str = DEFAULT_NODE_NAME
    # Derived mirror of the active node's URL, kept for older callers/tests.
    # Empty by default: a non-empty class default would be assigned after
    # `nodes` during __init__ and overwrite the node the caller passed in.
    node_url: str = ""
    hide_onboarding: bool = False
    # Per-user display names, keyed by provider + node identity + map id.
    map_aliases: dict[str, str] = field(default_factory=dict)

    def __post_init__(self) -> None:
        self.nodes = parse_node_entries(self.nodes)
        if find_node(self.nodes, self.active_node) is None:
            if self.nodes:
                self.active_node = self.nodes[0]["name"]
            else:
                object.__setattr__(self, "active_node", "")
        entry = find_node(self.nodes, self.active_node)
        object.__setattr__(self, "node_url", entry["url"] if entry else "")

    def __setattr__(self, name: str, value: object) -> None:
        object.__setattr__(self, name, value)
        # During __init__ a field may not be bound on the instance yet while
        # its class default still answers hasattr(). Mirroring node_url from
        # that half-built state reads node_url as its default ("") and wipes
        # every node passed to __init__ via parse_node_entries(). Only react
        # once both fields exist on the instance itself.
        state = self.__dict__
        if "nodes" not in state or "active_node" not in state:
            return
        if name == "node_url":
            url = str(value or "").strip()
            entry = find_node(self.nodes, self.active_node)
            # node_url is a derived mirror of the active node. Clearing it is
            # how __post_init__ and the nodes/active_node branch below record
            # "no active node"; it must never blank a real URL, or every node
            # passed to __init__ is wiped when dataclasses assigns this
            # field's default ("") after nodes and active_node.
            if not url:
                if entry is not None:
                    object.__setattr__(self, "node_url", entry["url"])
                return
            if url == (entry.get("url") if entry else None):
                return  # already the active node's address; nothing to mirror
            if entry is not None:
                entry["url"] = url
            elif any(node.get("url") == url for node in self.nodes):
                # The URL belongs to another node already: select it rather
                # than overwriting the active node's address with it.
                object.__setattr__(
                    self,
                    "active_node",
                    next(n["name"] for n in self.nodes if n.get("url") == url),
                )
            else:
                # No node yet: a real URL names the node the caller means.
                self.nodes = [{"name": DEFAULT_NODE_NAME, "url": url}]
                object.__setattr__(self, "active_node", DEFAULT_NODE_NAME)
        elif name in {"nodes", "active_node"}:
            entry = find_node(self.nodes, self.active_node)
            if entry is None and self.nodes:
                object.__setattr__(self, "active_node", self.nodes[0]["name"])
                entry = self.nodes[0]
            object.__setattr__(self, "node_url", entry["url"] if entry else "")

    def active_node_entry(self) -> dict[str, str] | None:
        return find_node(self.nodes, self.active_node)

    @property
    def active_node_url(self) -> str:
        entry = self.active_node_entry()
        return entry["url"] if entry else ""

    def set_active_node(self, name: str) -> bool:
        if find_node(self.nodes, name) is None:
            return False
        self.active_node = name
        return True

    @classmethod
    def load(cls) -> AppSettings:
        # Start from "no nodes" and let the file decide. Constructing with the
        # built-in node first would leave its URL in the instance as a stale
        # mirror of node_url, which the setter below would then write over the
        # user's real node when they have one saved.
        settings = cls(nodes=[], active_node="")
        path = settings_path()
        try:
            if path.exists():
                ensure_private_dir(path.parent)
                if os.name == "nt":
                    restrict_private_path(path)
                else:
                    path.chmod(0o600)
            raw = json.loads(path.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            # Missing or unreadable file (fresh install, or a corrupt one we
            # refuse to guess at): no saved nodes. Defaults are applied below,
            # just like a file that has no node keys.
            raw = {}
        if not isinstance(raw, dict):
            raw = {}
        for field in (
            "root",
            "public_url",
            "cloudflared_path",
            "data_dir",
            "creator_group_id",
        ):
            value = raw.get(field)
            if isinstance(value, str):
                setattr(settings, field, value)
        legacy_url = raw.get("node_url")
        # A saved node list replaces the built-in default rather than merging
        # with it, so a user who deleted the default node stays without it.
        # An empty list is only that intent if this file was written by a build
        # that shipped a node: earlier builds saved `[]` because there was
        # nothing to save, and those installs must gain the default now.
        saved_marker = raw.get("shipped_node")
        ships = bool(default_nodes())
        had_default = isinstance(saved_marker, str) and bool(saved_marker)
        if isinstance(raw.get("nodes"), list):
            listed = parse_node_entries(raw["nodes"])
            if not listed and ships and not had_default:
                listed = default_nodes()
            settings.nodes = listed
        elif isinstance(legacy_url, str) and legacy_url.strip():
            # Old settings files held one URL; migrate it to a named node.
            url = legacy_url.strip()
            try:
                normalized = normalize_node_url(url)
            except WorkflowError:
                pass  # keep it for the usual validation at first use
            else:
                # Same host as the built-in node: keep the built-in name so a
                # migrated install still recognises its session and install.
                builtin = next(
                    (node for node in default_nodes() if node["url"] == normalized),
                    None,
                )
                settings.nodes = [
                    builtin or {"name": DEFAULT_NODE_NAME, "url": normalized}
                ]
        if "active_node" in raw:
            active = raw.get("active_node")
            if not isinstance(active, str) or find_node(settings.nodes, active) is None:
                # The saved selection is gone; fall back to the first real node.
                active = settings.nodes[0]["name"] if settings.nodes else ""
            settings.active_node = active
        else:
            # No selection saved: pick the first node so node mode is usable.
            settings.active_node = settings.nodes[0]["name"] if settings.nodes else ""
        if not settings.nodes and "nodes" not in raw:
            # No node list and no legacy URL: a file that predates nodes (or a
            # fresh install) gets the built-in node so it works out of the box.
            settings.nodes = default_nodes()
            settings.active_node = settings.nodes[0]["name"] if settings.nodes else ""
        entry = find_node(settings.nodes, settings.active_node)
        object.__setattr__(settings, "node_url", entry["url"] if entry else "")
        if raw.get("provider") in {
            PROVIDER_CLOUDFLARE,
            PROVIDER_NAMED,
            PROVIDER_MANUAL,
            PROVIDER_NODE,
        }:
            settings.provider = raw["provider"]
        hide_onboarding = raw.get("hide_onboarding")
        if isinstance(hide_onboarding, bool):
            settings.hide_onboarding = hide_onboarding
        aliases = raw.get("map_aliases")
        if isinstance(aliases, dict):
            settings.map_aliases = {
                key: value
                for key, value in aliases.items()
                if isinstance(key, str) and isinstance(value, str) and key and value
            }
        try:
            settings.port = int(raw.get("port", settings.port))
        except (TypeError, ValueError):
            pass
        if not 0 <= settings.port <= 65535:
            settings.port = 0
        if not settings.data_dir:
            settings.data_dir = str(default_data_dir())
        return settings

    def save(self) -> None:
        path = settings_path()
        ensure_private_dir(path.parent)
        write_private_file(
            path,
            json.dumps(
                {
                    "root": self.root,
                    "provider": self.provider,
                    "public_url": self.public_url,
                    "cloudflared_path": self.cloudflared_path,
                    "port": self.port,
                    "data_dir": self.data_dir,
                    "creator_group_id": self.creator_group_id,
                    "nodes": self.nodes,
                    "active_node": self.active_node,
                    # Records which built-in node this file was written with,
                    # so an empty list can be read as "the user removed it"
                    # rather than "this build never had one".
                    "shipped_node": (default_nodes() or [{"url": ""}])[0]["url"],
                    "node_url": self.active_node_url,
                    "hide_onboarding": self.hide_onboarding,
                    "map_aliases": self.map_aliases,
                },
                indent=2,
            )
            + "\n",
        )


BOT_BINARY_NAMES = ("bot.exe", "bot", "scprp-map-bot.exe", "scprp-map-bot")


def bundled_bot_dirs() -> list[Path]:
    """Directories searched for a bot that shipped with a frozen GUI build.

    The release executables are PyInstaller one-file builds: the app code and
    the matching Rust bot are unpacked into ``sys._MEIPASS``, so that folder is
    searched first. A portable layout (a bot copied beside the executable) is
    covered by the ``sys.executable`` folder. A plain source run has neither
    and returns an empty list.
    """
    dirs: list[Path] = []
    if getattr(sys, "frozen", False):
        executable = getattr(sys, "executable", "")
        if executable:
            dirs.append(Path(executable).resolve().parent)
    meipass = getattr(sys, "_MEIPASS", "")
    if isinstance(meipass, str) and meipass:
        dirs.append(Path(meipass))
        # A PyInstaller 6 one-file build unpacks bundled data read-only and,
        # depending on how the spec names it, without the executable bit (on
        # Linux verified as mode 0400), so the bundled bot can be found but
        # not launched. Restore 0700/0755 inside the private, per-run
        # extraction folder; on failure the remaining sources still apply.
        for name in BOT_BINARY_NAMES:
            path = Path(meipass) / name
            try:
                if path.is_file() and not path.stat().st_mode & 0o111:
                    path.chmod(path.stat().st_mode | 0o755)
            except OSError:
                pass
    unique: list[Path] = []
    for directory in dirs:
        if directory not in unique:
            unique.append(directory)
    return unique


def find_bot(explicit: str | os.PathLike[str] | None = None) -> Path | None:
    """Locate the Rust bot binary.

    Order: ``--bot``, then ``SCPRP_MAP_BOT_BIN``, then the bot bundled with a
    frozen GUI executable (``sys._MEIPASS``, then beside ``sys.executable``),
    then a sibling of ``local_app.py``, then ``target/{release,debug}``, and
    finally ``PATH``. Everything before ``PATH`` is an absolute, so a frozen
    build never depends on the caller's working directory.
    """
    candidates: list[Path] = []
    if explicit:
        candidates.append(Path(explicit).expanduser())
    if os.environ.get("SCPRP_MAP_BOT_BIN"):
        candidates.append(Path(os.environ["SCPRP_MAP_BOT_BIN"]).expanduser())
    for directory in bundled_bot_dirs():
        candidates.extend(directory / name for name in BOT_BINARY_NAMES)
    here = Path(__file__).resolve().parent
    candidates.extend(here / name for name in BOT_BINARY_NAMES)
    candidates.extend(
        [
            here / "target" / "release" / ("bot.exe" if os.name == "nt" else "bot"),
            here / "target" / "debug" / ("bot.exe" if os.name == "nt" else "bot"),
        ]
    )
    for candidate in candidates:
        if candidate.is_file():
            return candidate.resolve()
    found = None
    for name in BOT_BINARY_NAMES:
        found = shutil.which(name)
        if found:
            break
    return Path(found).resolve() if found else None


def bot_lookup_text(bot: Path | None) -> str:
    """One line for ``--print-bot``: where ``find_bot`` found the bot, on stdout.

    Only the executable's basename is printed, never the full path: a frozen
    GUI unpacks its bot into a per-run temporary folder, and the Windows build
    has no console at all, so this exists for a terminal probe (release CI,
    support).
    """
    if bot is None:
        return "bot: not found"
    return f"bot: {bot.name}"


def find_cloudflared(explicit: str | os.PathLike[str] | None = None) -> Path | None:
    if explicit and str(explicit).strip():
        candidate = Path(explicit).expanduser()
        return candidate.resolve() if candidate.is_file() else None
    here = Path(__file__).resolve().parent
    for name in ("cloudflared.exe", "cloudflared"):
        candidate = here / name
        if candidate.is_file():
            return candidate.resolve()
    found = shutil.which("cloudflared")
    return Path(found).resolve() if found else None


def cloudflared_empty_config() -> str:
    """An explicit empty config prevents ambient cloudflared settings/tokens."""
    return "NUL" if os.name == "nt" else "/dev/null"


def disable_core_dumps_child() -> None:
    """Make the child never write a core file (Linux ``RLIMIT_CORE`` = 0).

    Runs in the forked child before ``exec``. A crash there while this process
    holds the API key must not spill it into a core dump on disk. Best effort:
    a platform or sandbox that refuses the limit leaves the default, and the
    conversion still has to run.
    """
    if os.name != "posix":
        return
    try:
        import resource

        resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
    except (ImportError, ValueError, OSError):
        pass


def disable_core_dumps_parent() -> None:
    """Never write a core file from the window process (Linux RLIMIT_CORE 0).

    Called once before any key is loaded. Lowering only the soft limit is
    enough here: nothing in this app raises it again, and a hard limit of 0
    could not be undone by a later launch. Best effort on other platforms and
    where the sandbox refuses.
    """
    if os.name != "posix":
        return
    try:
        import resource

        _, hard = resource.getrlimit(resource.RLIMIT_CORE)
        resource.setrlimit(resource.RLIMIT_CORE, (0, hard))
    except (ImportError, ValueError, OSError):
        pass


def close_inherited_descriptors_child() -> None:
    """Close every inherited descriptor above stderr in the forked child.

    ``subprocess`` already closes non-inheritable ones, but not descriptors
    something in this process deliberately marked inheritable (such as a
    pidfd). The child's own stdin/stdout/stderr are duplicated onto 0/1/2 by
    this point and nothing here waits on the pipe ends, so closing the rest
    loses nothing and makes ``/proc/<pid>/fd`` show only the pipes.
    """
    if os.name != "posix":
        return
    try:
        import resource

        ceiling = resource.getrlimit(resource.RLIMIT_NOFILE)[0]
    except (ImportError, ValueError, OSError):
        ceiling = 256
    if not isinstance(ceiling, int) or ceiling <= 0:
        ceiling = 256
    ceiling = min(ceiling, 1 << 16)
    for fd in range(3, ceiling):
        try:
            os.close(fd)
        except OSError:
            pass


def _child_launch_hardening() -> None:
    """Everything :class:`ProcessManager` runs in the forked child, in order."""
    disable_core_dumps_child()
    close_inherited_descriptors_child()


def child_environment() -> dict[str, str]:
    """Inherit ordinary process settings but never known credentials/config."""
    env = os.environ.copy()
    standalone = {
        "ROBLOX_API_KEY",
        "DISCORD_TOKEN",
        "DUCKDNS_TOKEN",
        "SECRET_ID",
        "SESSION_TOKEN_ID",
    }
    for name in list(env):
        upper = name.upper()
        if upper in standalone or upper.startswith(("TUNNEL_", "CLOUDFLARE_", "CF_")):
            env.pop(name, None)
    return env


MIN_REDACT_LENGTH = 8


class SecretText:
    """A one-shot credential holder that forgets its text when released.

    CPython cannot zeroize a string: it is immutable, and an equal literal may
    persist in the interned constants for the process's whole life. What this
    gives a credential is a short, explicit lifetime — exactly one reference
    this app controls, dropped in ``release()`` — plus a ``repr`` that never
    shows the value in a traceback or a debug print. It is deliberately not a
    ``str`` subclass: a subclass would copy the cleartext into its own base
    buffer, which no method could then clear.
    """

    __slots__ = ("_text",)

    def __init__(self, text: str) -> None:
        self._text: str = text

    def text(self) -> str:
        return self._text

    def release(self) -> None:
        self._text = ""

    def __repr__(self) -> str:
        return "SecretText('[redacted]')"

    def __str__(self) -> str:
        return "[redacted]"

    def __format__(self, spec: str) -> str:
        # An f-string or str.format of the holder must not fall back to the
        # value: redacted, like `str()`.
        return format("[redacted]", spec)


def redact_secrets(value: object, secrets: Sequence[str]) -> object:
    """Redact every string in an event payload, including nested warnings.

    Every secret is matched literally. A secret containing a space (a
    space-separated pair pasted into one field) is ALSO matched with any run of
    whitespace in place of that space, so a wrapped log line or a re-indented
    traceback cannot split it into two pieces that no longer match. Secrets
    shorter than ``MIN_REDACT_LENGTH`` are matched the same way; they are
    refused at the point a key is entered instead, because a short key could
    not be hidden everywhere it might appear.
    """
    active = [secret for secret in secrets if secret]
    if not active:
        return _redact_shape(value, lambda text: text)

    def scrub(text: str) -> str:
        for secret in active:
            if len(secret) >= MIN_REDACT_LENGTH:
                # Any whitespace inside the secret is one gap: a traceback
                # indent or a wrapped log line can split the key into two
                # fragments that a literal match would miss.
                pieces = secret.split()
                if len(pieces) > 1:
                    text = re.sub(
                        r"\s+".join(map(re.escape, pieces)), "[redacted]", text
                    )
            text = text.replace(secret, "[redacted]")
        return text

    return _redact_shape(value, scrub)


def _redact_shape(value: object, scrub: Callable[[str], str]) -> object:
    """Apply ``scrub`` to every string inside a payload, at any depth."""
    if isinstance(value, str):
        return scrub(value)
    if isinstance(value, dict):
        return {
            _redact_shape(key, scrub): _redact_shape(item, scrub)
            for key, item in value.items()
        }
    if isinstance(value, list):
        return [_redact_shape(item, scrub) for item in value]
    if isinstance(value, tuple):
        return tuple(_redact_shape(item, scrub) for item in value)
    return value


def redact_diagnostics(text: str, secrets: Sequence[str]) -> str:
    """Strip identity and home paths from diagnostics meant to be shared.

    A support bundle must not reveal the operator's account name or local
    directory layout. Only stable, non-identifying placeholders remain.
    """
    value = redact_secrets(text, secrets)
    home = Path.home()
    names: set[str] = {home.name}
    try:
        names.add(getpass.getuser())
    except Exception:
        pass
    for variable in ("USER", "USERNAME", "LOGNAME"):
        candidate = os.environ.get(variable, "").strip()
        if candidate:
            names.add(candidate)
    value = value.replace(str(home), "~")
    for name in sorted(names, key=len, reverse=True):
        if len(name) < 2:
            continue
        value = value.replace(f"/home/{name}", "/home/<user>")
        value = value.replace(f"/Users/{name}", "/Users/<user>")
        value = value.replace(f"C:\\Users\\{name}", "C:\\Users\\<user>")
        value = value.replace(name, "<user>")
    return str(value)


def normalize_node_url(value: str) -> str:
    """Validate a node base URL; embedded credentials and queries are refused."""
    try:
        return normalize_public_url(value)
    except WorkflowError as exc:
        raise WorkflowError(f"Invalid node URL: {exc}") from exc


def node_key(node_url: str) -> str:
    """Stable, non-secret key for a node's private install/session entries."""
    try:
        normalized = normalize_node_url(node_url)
    except WorkflowError:
        normalized = node_url.strip()
    return hashlib.sha256(normalized.encode("utf-8")).hexdigest()


def normalize_map_alias(value: object) -> str | None:
    """Return a display alias, "" to clear one, or None for an invalid name."""
    if not isinstance(value, str):
        return None
    name = value.strip()
    if not name:
        return ""
    if len(name) > MAX_MAP_ALIAS_LENGTH:
        return None
    if any(ord(char) < 32 or ord(char) == 127 for char in name):
        return None
    return name


def map_alias_key(provider: str, node_identity: str, map_id: str) -> str:
    """Collision-safe key isolating an alias by provider, node and map id."""
    return json.dumps([provider, node_identity, map_id], separators=(",", ":"))


def safe_map_id(value: object) -> str:
    """Accept only ids safe in both a URL query and a local addon filename.

    Node responses are untrusted input; an id containing separators or query
    syntax must never reach a path join or an endpoint request.
    """
    text = str(value).strip()
    if RECONVERT_SOURCE_RE.fullmatch(text) is None:
        raise WorkflowError(NODE_MAP_ID_MESSAGE)
    return text


def node_session_path(data_dir: Path, node_url: str | None = None) -> Path:
    if node_url is not None:
        return node_sessions_path(data_dir)
    return Path(data_dir).expanduser() / NODE_SESSION_FILENAME


def node_install_path(data_dir: Path, node_url: str | None = None) -> Path:
    if node_url is not None:
        return node_installs_path(data_dir)
    return Path(data_dir).expanduser() / NODE_INSTALL_FILENAME


def node_sessions_path(data_dir: Path) -> Path:
    return Path(data_dir).expanduser() / NODE_SESSIONS_FILENAME


def node_installs_path(data_dir: Path) -> Path:
    return Path(data_dir).expanduser() / NODE_INSTALLS_FILENAME


def _read_node_store(path: Path) -> dict[str, Any]:
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError, UnicodeError):
        return {}
    if not isinstance(raw, dict) or not isinstance(raw.get("nodes"), dict):
        return {}
    return raw["nodes"]


def _write_node_store(path: Path, nodes: dict[str, Any]) -> None:
    write_private_file(
        path,
        json.dumps(
            {"version": NODE_STORE_VERSION, "nodes": nodes},
            indent=2,
            sort_keys=True,
        )
        + "\n",
    )


def migrate_legacy_node_state(data_dir: Path, node_url: str) -> None:
    """Copy the old single-node files into the entries for the active node."""
    key = node_key(node_url)
    installs = _read_node_store(node_installs_path(data_dir))
    sessions = _read_node_store(node_sessions_path(data_dir))
    legacy_install = load_node_install(data_dir)
    legacy_session = load_node_session(data_dir)
    if legacy_install is not None and key not in installs:
        installs[key] = {"clientId": legacy_install}
        _write_node_store(node_installs_path(data_dir), installs)
        try:
            node_install_path(data_dir).unlink(missing_ok=True)
        except OSError:
            pass
    if legacy_session is not None and key not in sessions:
        sessions[key] = legacy_session
        _write_node_store(node_sessions_path(data_dir), sessions)
        try:
            node_session_path(data_dir).unlink(missing_ok=True)
        except OSError:
            pass


def node_state_exists(data_dir: Path, node_url: str) -> bool:
    """True when this node has a stored install id or session."""
    key = node_key(node_url)
    return key in _read_node_store(
        node_sessions_path(data_dir)
    ) or key in _read_node_store(node_installs_path(data_dir))


def load_node_install(data_dir: Path, node_url: str | None = None) -> str | None:
    """Read the install id; missing or malformed means generate a new one."""
    if node_url is None:
        try:
            raw = json.loads(node_install_path(data_dir).read_text(encoding="utf-8"))
        except (OSError, ValueError, UnicodeError):
            return None
        if not isinstance(raw, dict):
            return None
        value: object = raw.get("clientId")
    else:
        entry = _read_node_store(node_installs_path(data_dir)).get(node_key(node_url))
        value = entry.get("clientId") if isinstance(entry, dict) else None
    if not isinstance(value, str) or not value.strip():
        return None
    return value.strip()


def ensure_node_install(data_dir: Path, node_url: str | None = None) -> str:
    """Create once per node and reuse a random install id for activation."""
    existing = load_node_install(data_dir, node_url)
    if existing is not None:
        return existing
    client_id = secrets.token_urlsafe(24)
    if node_url is None:
        write_private_file(
            node_install_path(data_dir),
            json.dumps({"clientId": client_id}) + "\n",
        )
    else:
        path = node_installs_path(data_dir)
        nodes = _read_node_store(path)
        nodes[node_key(node_url)] = {"clientId": client_id}
        _write_node_store(path, nodes)
    return client_id


def load_node_session(
    data_dir: Path, node_url: str | None = None
) -> dict[str, Any] | None:
    """Read this node's private session; missing or malformed means re-activate."""
    if node_url is None:
        try:
            raw = json.loads(node_session_path(data_dir).read_text(encoding="utf-8"))
        except (OSError, ValueError, UnicodeError):
            return None
    else:
        entry = _read_node_store(node_sessions_path(data_dir)).get(node_key(node_url))
        raw = entry if isinstance(entry, dict) else None
    if not isinstance(raw, dict):
        return None
    token = raw.get("token")
    expires = raw.get("expiresAt")
    if not isinstance(token, str) or not token:
        return None
    if isinstance(expires, bool) or not isinstance(expires, (int, float)):
        return None
    return {"token": token, "expiresAt": float(expires)}


def save_node_session(
    data_dir: Path, token: str, expires_at: float, node_url: str | None = None
) -> None:
    """Persist only the session token and expiry, with user-only access."""
    session = {"token": token, "expiresAt": expires_at}
    if node_url is None:
        write_private_file(node_session_path(data_dir), json.dumps(session) + "\n")
        return
    path = node_sessions_path(data_dir)
    nodes = _read_node_store(path)
    nodes[node_key(node_url)] = session
    _write_node_store(path, nodes)


def clear_node_session(data_dir: Path, node_url: str | None = None) -> None:
    if node_url is None:
        try:
            node_session_path(data_dir).unlink(missing_ok=True)
        except OSError:
            pass
        return
    path = node_sessions_path(data_dir)
    nodes = _read_node_store(path)
    key = node_key(node_url)
    if key in nodes:
        del nodes[key]
        _write_node_store(path, nodes)


def node_session_valid(session: dict[str, Any], now: float | None = None) -> bool:
    """Treat a token as expired slightly early so it cannot expire mid-upload."""
    expiry = float(session.get("expiresAt", 0.0))
    return expiry > (time.time() if now is None else now) + NODE_EXPIRY_SKEW


def _node_error_detail(raw: bytes, secrets: Sequence[str]) -> str:
    text = raw.decode("utf-8", errors="replace").strip()
    # Redact first: truncating a long secret would leave a partial token that
    # redaction can no longer match, leaking it into the displayed message.
    return str(redact_secrets(text, secrets))[:200]


def _read_node_body(readable: Any) -> bytes:
    """Read at most MAX_NODE_RESPONSE_BYTES(+1 to detect truncation)."""
    chunks: list[bytes] = []
    remaining = MAX_NODE_RESPONSE_BYTES + 1
    while remaining > 0:
        chunk = readable.read(remaining)
        if not chunk:
            break
        chunks.append(chunk)
        remaining -= len(chunk)
    raw = b"".join(chunks)
    if len(raw) > MAX_NODE_RESPONSE_BYTES:
        raise WorkflowError(NODE_RESPONSE_TOO_LARGE_MESSAGE)
    return raw


def _url_origin(url: str) -> tuple[str, str, int | None]:
    split = urlsplit(url)
    try:
        port = split.port
    except ValueError:
        port = None
    return split.scheme.lower(), (split.hostname or "").lower(), port


def _same_origin(first: str, second: str) -> bool:
    first_scheme, first_host, first_port = _url_origin(first)
    second_scheme, second_host, second_port = _url_origin(second)
    defaults = {"http": 80, "https": 443, "ftp": 21}
    first_port = first_port or defaults.get(first_scheme)
    second_port = second_port or defaults.get(second_scheme)
    return (
        first_scheme == second_scheme
        and first_host == second_host
        and first_port == second_port
    )


class _SafeRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Follow same-origin redirects; never send credentials across origins.

    urllib keeps the Authorization header on redirects and, on older Python
    versions, forwards the POST body on 307/308. A node that answers an
    activation with a cross-origin redirect must not receive the install id
    (clientId) or the session token.
    """

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        target = urljoin(req.full_url, newurl)
        if not _same_origin(req.full_url, target):
            try:
                fp.close()
            except (AttributeError, OSError):
                pass
            raise WorkflowError(NODE_CROSS_ORIGIN_REDIRECT_MESSAGE)
        # Validate and follow the same resolved URL. urllib normally passes an
        # already-absolute newurl, but resolving here keeps relative targets
        # consistent with the origin check on every Python version.
        return super().redirect_request(req, fp, code, msg, headers, target)


_NODE_OPENER = urllib.request.build_opener(_SafeRedirectHandler())


def _retry_after_seconds(value: str | None) -> int:
    """Read a numeric Retry-After header without echoing its contents."""
    if not value:
        return 2
    try:
        return max(1, min(60, int(value.strip())))
    except (ValueError, AttributeError):
        return 2


def _node_request(
    url: str,
    body: bytes | None,
    headers: dict[str, str],
    timeout: float,
    secrets: Sequence[str],
    method: str = "POST",
    unsupported: bool = False,
) -> dict[str, Any]:
    """Call the node with a timeout, never echoing raw error bodies."""
    request = urllib.request.Request(url, data=body, headers=headers, method=method)
    try:
        with _NODE_OPENER.open(request, timeout=timeout) as response:
            raw = _read_node_body(response)
    except urllib.error.HTTPError as exc:
        try:
            if exc.code == 401:
                raise NodeUnauthorized("The node rejected the credential.") from None
            if exc.code == 404:
                if unsupported:
                    raise NodeUnsupported("The node does not support jobs.") from None
                raise WorkflowError(NODE_NOT_FOUND_MESSAGE) from None
            if exc.code == 405 and unsupported:
                raise NodeUnsupported("The node does not support jobs.") from None
            if exc.code == 413:
                raise WorkflowError(
                    "The map is too large for the node (100 MB limit)."
                ) from None
            if exc.code == 429:
                raise NodeBusy(
                    _retry_after_seconds(exc.headers.get("Retry-After"))
                ) from None
            try:
                detail = _node_error_detail(_read_node_body(exc), secrets)
            except OSError:
                detail = ""
            raise WorkflowError(
                f"The node returned HTTP {exc.code}." + (f" {detail}" if detail else "")
            ) from None
        finally:
            exc.close()
    except (urllib.error.URLError, TimeoutError, OSError):
        # No exception detail: it may embed the URL, token, or code.
        raise WorkflowError(
            "Could not reach the map node. Check the Node URL in Settings."
        ) from None
    try:
        value = json.loads(raw)
    except (ValueError, UnicodeError):
        raise WorkflowError("The node returned an unexpected response.") from None
    if not isinstance(value, dict):
        raise WorkflowError("The node returned an unexpected response.")
    return value


def _node_json_request(
    url: str,
    body: bytes,
    headers: dict[str, str],
    timeout: float,
    secrets: Sequence[str],
) -> dict[str, Any]:
    """POST to the node with a timeout, never echoing raw error bodies."""
    return _node_request(url, body, headers, timeout, secrets, method="POST")


def node_activate(
    base_url: str, credential: dict[str, str], secrets: Sequence[str]
) -> dict[str, Any]:
    """Exchange an install id or an optional one-time code for a session."""
    result = _node_json_request(
        f"{base_url}/v1/activate",
        json.dumps(credential).encode("utf-8"),
        {"Content-Type": "application/json"},
        NODE_ACTIVATE_TIMEOUT,
        secrets,
    )
    token = result.get("token")
    expires = result.get("expiresAt")
    if not isinstance(token, str) or not token:
        raise WorkflowError("The node did not return a session token.")
    if isinstance(expires, bool) or not isinstance(expires, (int, float)):
        raise WorkflowError("The node did not return a valid session expiry.")
    activated: dict[str, Any] = {"token": token, "expiresAt": float(expires)}
    base = result.get("baseUrl")
    if isinstance(base, str) and base.strip():
        try:
            activated["baseUrl"] = normalize_node_url(base)
        except WorkflowError:
            pass  # Fall back to the URL configured in Settings.
    return activated


def read_node_import(path: Path) -> bytes:
    """Read the raw place file, refusing oversize input without naming paths."""
    if not path.is_file():
        raise WorkflowError("Choose a .rbxl or .rbxlx file to import.")
    if path.suffix.lower() not in SUPPORTED_EXTENSIONS:
        raise WorkflowError("Node imports need a .rbxl, .rbxlx, .rbxm or .rbxmx file.")
    try:
        size = path.stat().st_size
        if size > MAX_NODE_IMPORT_BYTES:
            raise WorkflowError("The map is larger than the node's 100 MB limit.")
        raw = path.read_bytes()
    except OSError:
        raise WorkflowError("Could not read the map file for upload.") from None
    if len(raw) > MAX_NODE_IMPORT_BYTES:
        raise WorkflowError("The map is larger than the node's 100 MB limit.")
    return raw


def remove_text_query(remove_text: bool, separator: str = "?") -> str:
    """Query suffix for node sign text.

    Checked (``True``) sends ``remove_text=1`` (the old refusal): both old
    and new nodes leave sign text out, and it overrides ``signs=1``.

    Unchecked (``False``) sends ``signs=1&remove_text=0``. New nodes read
    ``signs=1`` and include the text. Old nodes ignore the unknown ``signs``
    flag, already default to including text, and see ``remove_text=0`` as "do
    not remove" -- so they include the text too. Either way unchecked keeps
    sign text; checked always strips it.
    """
    if remove_text:
        return f"{separator}remove_text=1"
    return f"{separator}signs=1&remove_text=0"


def node_import(
    base_url: str,
    token: str,
    raw: bytes,
    secrets: Sequence[str],
    remove_text: bool = False,
) -> dict[str, Any]:
    """Upload a raw place file; the node converts it and returns the addon."""
    result = _node_json_request(
        f"{base_url}/v1/import{remove_text_query(remove_text)}",
        raw,
        {
            "Authorization": f"Bearer {token}",
            "Content-Type": "application/octet-stream",
        },
        NODE_IMPORT_TIMEOUT,
        secrets,
    )
    addon = result.get("addon")
    url = result.get("url")
    if not isinstance(addon, str) or not addon.strip():
        raise WorkflowError("The node did not return an addon script.")
    if not isinstance(url, str) or not url.strip():
        raise WorkflowError("The node did not return a public URL.")
    uploaded: dict[str, Any] = {
        "id": result.get("id"),
        "addon": addon,
        "url": url.strip(),
    }
    map_token = result.get("token")
    if isinstance(map_token, str) and map_token:
        uploaded["token"] = map_token
    return uploaded


def _safe_int(value: object, default: int) -> int:
    if isinstance(value, bool) or not isinstance(value, (int, float, str)):
        return default
    try:
        return int(value)
    except (ValueError, TypeError, OverflowError):
        return default


def format_eta_minutes(secs: object, *, left: bool = True) -> str:
    """Render an ETA in whole minutes, clamped to 1..60; unknown means estimating."""
    if isinstance(secs, bool) or secs is None:
        return "estimating…"
    if isinstance(secs, str):
        try:
            value = float(secs.strip())
        except ValueError:
            return "estimating…"
    elif isinstance(secs, (int, float)):
        value = float(secs)
    else:
        return "estimating…"
    minutes = max(1, min(60, int(value / 60.0 + 0.5)))
    return f"about {minutes} min" + (" left" if left else "")


def script_size_bytes(script: str) -> int:
    """UTF-8 byte length of the script as written to the addon file."""
    return len(script.encode("utf-8"))


def format_script_size(num_bytes: int) -> str:
    """Render a byte count as a compact B/KB/MB label."""
    size = max(0, int(num_bytes))
    if size < 1024:
        return f"{size} B"
    if size < 1024 * 1024:
        return f"{size / 1024:.1f} KB"
    return f"{size / (1024 * 1024):.1f} MB"


def script_size_text(script: str) -> str:
    """Muted size label for a displayed script; empty means no script shown."""
    if not script:
        return ""
    return f"Script: {format_script_size(script_size_bytes(script))}"


def node_job_create(
    base_url: str,
    token: str,
    raw: bytes,
    secrets: Sequence[str],
    remove_text: bool = False,
    on_job_id: Callable[[str], None] | None = None,
) -> str:
    """Submit raw place bytes to the node's job queue; 404/405 means legacy.

    ``on_job_id`` runs as soon as the node answers, before the caller can be
    interrupted by a Stop. It lets the workflow register a cancellable job even
    when the stop arrived while the POST was in flight.
    """
    result = _node_request(
        f"{base_url}/v1/jobs{remove_text_query(remove_text)}",
        raw,
        {
            "Authorization": f"Bearer {token}",
            "Content-Type": "application/octet-stream",
        },
        NODE_IMPORT_TIMEOUT,
        secrets,
        method="POST",
        unsupported=True,
    )
    job_id = result.get("jobId")
    if not isinstance(job_id, str) or not job_id.strip():
        raise WorkflowError("The node did not return a job identifier.")
    job_id = job_id.strip()
    if on_job_id is not None:
        on_job_id(job_id)
    return job_id


def node_job_fresh(
    base_url: str,
    token: str,
    source: str,
    secrets: Sequence[str],
    remove_text: bool = False,
    on_job_id: Callable[[str], None] | None = None,
) -> str:
    """Queue a fresh conversion of an existing map, without uploading bytes."""
    if RECONVERT_SOURCE_RE.fullmatch(source) is None:
        raise WorkflowError("That map id cannot be reconverted.")
    path = (
        f"/v1/jobs?fresh=1&source={quote(source, safe='')}"
        f"{remove_text_query(remove_text, '&')}"
    )
    result = _node_request(
        f"{base_url}{path}",
        None,
        {"Authorization": f"Bearer {token}"},
        NODE_IMPORT_TIMEOUT,
        secrets,
        method="POST",
        unsupported=True,
    )
    job_id = result.get("jobId")
    if not isinstance(job_id, str) or not job_id.strip():
        raise WorkflowError("The node did not return a job identifier.")
    job_id = job_id.strip()
    if on_job_id is not None:
        on_job_id(job_id)
    return job_id


def node_job_status(
    base_url: str,
    token: str,
    job_id: str,
    secrets: Sequence[str],
    after: int | None = None,
) -> dict[str, Any]:
    """Return one sanitized progress snapshot for a queued/running job."""
    path = f"/v1/job/{quote(job_id, safe='')}"
    if after is not None:
        path += f"?logCursor={max(0, int(after))}"
    result = _node_request(
        f"{base_url}{path}",
        None,
        {"Authorization": f"Bearer {token}"},
        NODE_MANAGE_TIMEOUT,
        secrets,
        method="GET",
    )
    state = str(result.get("state") or "")
    snapshot: dict[str, Any] = {
        "state": state,
        "cached": result.get("cached") is True,
        "logs": [],
        "error": node_job_error(result.get("error"), secrets),
    }
    raw_logs = result.get("logs")
    if isinstance(raw_logs, list):
        for item in raw_logs:
            if not isinstance(item, dict):
                continue
            seq = _safe_int(item.get("seq"), -1)
            text = item.get("text")
            if seq >= 0 and isinstance(text, str):
                snapshot["logs"].append({"seq": seq, "text": text[:500]})
    if state in {"done", "failed"}:
        snapshot["result"] = result.get("result")
        return snapshot
    raw_eta = result.get("etaSecs")
    eta = None
    if isinstance(raw_eta, (int, float)) and not isinstance(raw_eta, bool):
        eta = max(0, int(raw_eta))
    if state == "queued":
        position = max(1, _safe_int(result.get("position"), 1))
        snapshot.update(
            {
                "kind": "queued",
                "position": position,
                "waitSecs": (
                    eta if eta is not None else position * NODE_JOB_WAIT_PER_POSITION
                ),
                "percent": 0,
            }
        )
        return snapshot
    snapshot.update(
        {
            "kind": "running",
            "percent": max(0, min(100, _safe_int(result.get("percent"), 0))),
            "stage": str(result.get("stage") or "Working with the map")[:80],
            "detail": str(result.get("detail") or "")[:80],
            "etaSecs": eta,
        }
    )
    return snapshot


NODE_JOB_ERROR_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9 ,.\-_]{2,119}$")


def node_job_error(value: object, secrets: Sequence[str]) -> str | None:
    """Accept only fixed, short reason strings; never echo raw response bodies."""
    if not isinstance(value, str):
        return None
    stripped = value.strip()
    if len(stripped) > 120:
        return None
    text = str(redact_secrets(stripped, secrets))
    if not NODE_JOB_ERROR_RE.fullmatch(text):
        return None
    return text


# Keep notifier processes alive until they exit so garbage collection cannot
# emit "subprocess is still running" warnings while the GUI keeps working.
_NOTIFICATION_PROCESSES: list[subprocess.Popen[bytes]] = []


def desktop_notify(title: str, message: str) -> bool:
    """Fire-and-forget desktop notice; silently no-op if no notifier exists."""
    safe_title = " ".join(str(title).split())[:80]
    safe_message = " ".join(str(message).split())[:160]
    try:
        if sys.platform == "darwin":
            script = (
                f'display notification "{safe_message.replace(chr(34), chr(39))}" '
                f'with title "{safe_title.replace(chr(34), chr(39))}"'
            )
            command = ["osascript", "-e", script]
        elif os.name == "nt":
            ps = (
                "Add-Type -AssemblyName System.Windows.Forms; "
                "$icon=[System.Windows.Forms.SystemIcons]::Information; "
                "$note=New-Object System.Windows.Forms.NotifyIcon; "
                f"$note.Icon=$icon; $note.BalloonTipTitle='{safe_title}'; "
                f"$note.BalloonTipText='{safe_message}'; "
                "$note.Visible=$true; $note.ShowBalloonTip(3000)"
            )
            command = [
                "powershell.exe",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                ps,
            ]
        else:
            command = ["notify-send", safe_title, safe_message]
        executable = shutil.which(command[0])
        if not executable:
            return False
        options: dict[str, object] = {
            "stdin": subprocess.DEVNULL,
            "stdout": subprocess.DEVNULL,
            "stderr": subprocess.DEVNULL,
            "env": child_environment(),
        }
        if os.name == "nt":
            options["creationflags"] = getattr(subprocess, "CREATE_NO_WINDOW", 0)
        process = subprocess.Popen(
            [executable, *command[1:]], **options  # type: ignore[arg-type]
        )
        _NOTIFICATION_PROCESSES.append(process)
        _NOTIFICATION_PROCESSES[:] = [
            item for item in _NOTIFICATION_PROCESSES if item.poll() is None
        ]
        return True
    except (OSError, ValueError):
        return False


def node_job_result(result: object) -> dict[str, Any]:
    """Validate a completed job's result without echoing server error text."""
    if not isinstance(result, dict):
        raise WorkflowError(NODE_JOB_FAILED_MESSAGE)
    addon = result.get("addon")
    url = result.get("url")
    if not isinstance(addon, str) or not addon.strip():
        raise WorkflowError(NODE_JOB_FAILED_MESSAGE)
    if not isinstance(url, str) or not url.strip():
        raise WorkflowError(NODE_JOB_FAILED_MESSAGE)
    completed: dict[str, Any] = {
        "id": result.get("id"),
        "addon": addon,
        "url": url.strip(),
    }
    token = result.get("token")
    if isinstance(token, str) and token:
        completed["token"] = token
    return completed


def node_job_cancel(
    base_url: str, token: str, job_id: str, secrets: Sequence[str]
) -> None:
    """Best-effort cancellation of a node job owned by this session."""
    _node_request(
        f"{base_url}/v1/job/{quote(job_id, safe='')}",
        None,
        {"Authorization": f"Bearer {token}"},
        NODE_MANAGE_TIMEOUT,
        secrets,
        method="DELETE",
    )


def format_map_created(value: object) -> str:
    """Render a node creation timestamp without echoing unexpected node data."""
    if isinstance(value, bool) or not isinstance(value, (int, float, str)):
        return "unknown date"
    if isinstance(value, str):
        text = value.strip()
        if not text:
            return "unknown date"
        try:
            parsed = datetime.fromisoformat(text.replace("Z", "+00:00"))
        except ValueError:
            return "unknown date"
        return parsed.strftime("%Y-%m-%d %H:%M")
    if value <= 0:
        return "unknown date"
    try:
        return datetime.fromtimestamp(float(value)).strftime("%Y-%m-%d %H:%M")
    except (ValueError, OSError, OverflowError):
        return "unknown date"


# Fixed labels for the integer counts recorded in map metadata. Only these
# labels and numbers reach the UI: unexpected keys or free-form values in the
# metadata are never echoed (so a node can't put a credential in the report).
CONVERSION_QUALITY_GROUPS: tuple[tuple[str, tuple[tuple[str, str], ...]], ...] = (
    (
        "Unions",
        (
            ("union_box", "union boxes"),
            ("union_rebuilt", "rebuilt unions"),
            ("union_whole_shapes", "whole-shape unions"),
            ("union_shapes_unreadable", "unreadable union shapes"),
        ),
    ),
    (
        "Terrain",
        (
            ("terrain_meshes", "terrain mesh assets"),
            ("terrain_colliders", "terrain colliders"),
            ("terrain_new_uploads", "new uploads"),
            ("terrain_in_review", "review-pending assets"),
        ),
    ),
    ("Fixes", (("double_sided_fixed", "double-sided fixes"),)),
    (
        "Shape colliders",
        (
            ("mesh_shape_colliders", "mesh shape colliders"),
            ("union_shape_colliders", "union shape colliders"),
            ("shape_collider_boxes", "collider boxes"),
        ),
    ),
    (
        "Unsupported / approximations",
        (
            ("pbr_approximation", "PBR approximations"),
            ("material_variant", "custom-material colour approximations"),
            ("material_variant_textured", "custom-material texture approximations"),
            ("material_service_textured", "MaterialService texture approximations"),
            ("negate_skipped", "skipped cut-outs"),
            ("intersect_box", "intersect-union boxes"),
        ),
    ),
)


def conversion_quality_lines(metadata: object) -> list[str]:
    """Render the conversion counts already present in map metadata.

    ``metadata`` is a map dict carrying ``issueCounts`` (converter/node) or
    ``issue_counts`` (saved map file). Keys that aren't recorded are left out
    entirely; only non-negative integer values are shown, so absent metadata
    produces no report and no metadata text can leak into it.
    """
    if not isinstance(metadata, dict):
        return []
    counts = metadata.get("issueCounts")
    if not isinstance(counts, dict):
        counts = metadata.get("issue_counts")
    if not isinstance(counts, dict):
        return []
    lines: list[str] = []
    for group, labels in CONVERSION_QUALITY_GROUPS:
        details: list[str] = []
        for key, label in labels:
            value = counts.get(key)
            if isinstance(value, bool):
                continue
            count = _safe_int(value, -1)
            if count < 0:
                continue
            if count == 1:
                if label.endswith("boxes"):
                    label = label[:-5] + "box"
                elif label.endswith(("xes", "ches", "shes")):
                    label = label[:-2]
                elif label.endswith("s"):
                    label = label[:-1]
            details.append(f"{count} {label}")
        if details:
            lines.append(f"{group}: {', '.join(details)}")
    return lines


class NodeClient:
    """Bearer-authenticated access to one node's map management endpoints.

    The install id and session are kept under this node's key, so switching
    nodes never reuses another node's credential. An expired or rejected token
    is refreshed once and the request retried. Every value added to
    ``secrets`` is kept out of errors, logs and events.
    """

    def __init__(
        self,
        base_url: str,
        data_dir: Path,
        secrets: Sequence[str] = (),
        node_url: str | None = None,
    ) -> None:
        self.configured_url = base_url
        self.base_url = base_url
        self.node_url = node_url or base_url
        self.data_dir = Path(data_dir)
        self._secrets: list[str] = list(secrets)

    @property
    def secrets(self) -> tuple[str, ...]:
        return tuple(self._secrets)

    def _activate(self) -> dict[str, Any]:
        # Management happens outside LocalWorkflow._run_node, so guard here as
        # well before any install or session file is written.
        prepare_data_dir(self.data_dir)
        try:
            client_id = ensure_node_install(self.data_dir, self.node_url)
        except OSError:
            raise WorkflowError(
                "Could not save the local install identifier. Check the data folder."
            ) from None
        self._secrets.append(client_id)
        activated = node_activate(
            self.configured_url, {"clientId": client_id}, self.secrets
        )
        token = str(activated["token"])
        self._secrets.append(token)
        save_node_session(
            self.data_dir, token, float(activated["expiresAt"]), self.node_url
        )
        base = activated.get("baseUrl")
        if isinstance(base, str) and base:
            self.base_url = base
        return activated

    def _session(self) -> dict[str, Any]:
        session = load_node_session(self.data_dir, self.node_url)
        if session is None or not node_session_valid(session):
            return self._activate()
        token = str(session.get("token") or "")
        if token and token not in self._secrets:
            self._secrets.append(token)
        return session

    def _request(self, method: str, path: str, *, retry: bool = True) -> dict[str, Any]:
        # Covers the 401 path too: clear_node_session writes before _activate.
        prepare_data_dir(self.data_dir)
        session = self._session()
        headers = {"Authorization": f"Bearer {session['token']}"}
        try:
            return _node_request(
                f"{self.base_url}{path}",
                None,
                headers,
                NODE_MANAGE_TIMEOUT,
                self.secrets,
                method=method,
            )
        except NodeUnauthorized:
            if not retry:
                raise
            clear_node_session(self.data_dir, self.node_url)
            self._activate()
            return self._request(method, path, retry=False)

    def list_maps(self) -> list[dict[str, Any]]:
        """Return the maps owned by the current session on the node."""
        result = self._request("GET", "/v1/maps")
        raw = result.get("maps")
        if not isinstance(raw, list):
            raise WorkflowError("The node returned an unexpected map list.")
        maps: list[dict[str, Any]] = []
        for item in raw:
            if not isinstance(item, dict):
                continue
            map_id = item.get("id")
            if not isinstance(map_id, str) or not map_id.strip():
                continue
            entry: dict[str, Any] = {
                "id": map_id,
                "name": str(item.get("name") or map_id),
                "total": item.get("total", "?"),
                "token": str(item.get("token") or ""),
                "created": item.get("created"),
                "bytes": item.get("bytes"),
                "_source": "node",
            }
            # Older nodes omit conversion notes; carry them through when
            # present so the same report works for node and local maps.
            counts = item.get("issueCounts")
            if isinstance(counts, dict):
                entry["issueCounts"] = counts
            maps.append(entry)
        return maps

    def get_addon(self, map_id: str, remove_text: bool = False) -> dict[str, str]:
        """Rebuild one map's addon script and public URL from the node."""
        map_id = safe_map_id(map_id)
        path = (
            f"/v1/addon?id={quote(map_id, safe='')}"
            f"{remove_text_query(remove_text, '&')}"
        )
        result = self._request("GET", path)
        addon = result.get("addon")
        url = result.get("url")
        if not isinstance(addon, str) or not addon.strip():
            raise WorkflowError("The node did not return an addon script.")
        if not isinstance(url, str) or not url.strip():
            raise WorkflowError("The node did not return a public URL.")
        return {
            "id": str(result.get("id") or map_id),
            "addon": addon,
            "url": url.strip(),
        }

    def delete_map(self, map_id: str) -> None:
        """Remove one of the session's maps from the node."""
        map_id = safe_map_id(map_id)
        self._request("DELETE", f"/v1/map/{quote(map_id, safe='')}")


def build_convert_command(
    bot: Sequence[str],
    input_path: Path,
    data_dir: Path,
    root: str = "",
    creator_group_id: str = "",
    source_url: str = "",
) -> list[str]:
    source: list[str] = ["--input", str(input_path)]
    if source_url:
        source = ["--url", source_url.strip()]
    command = [
        *bot,
        "local-convert",
        *source,
        "--data-dir",
        str(data_dir),
        "--api-key-stdin",
    ]
    if root.strip():
        command.extend(["--root", root.strip()])
    group_id = normalize_creator_group_id(creator_group_id)
    if group_id:
        command.extend(["--creator-group-id", group_id])
    return command


def local_serve_supports_signs(bot: Sequence[str]) -> bool:
    """Probe the bot's config-free top-level help for ``local-serve --signs``.

    Help never starts a server or changes any map state. An empty/failed
    answer is an unknown capability and is reported instead of guessed.
    """
    try:
        result = subprocess.run(
            [*map(str, bot), "--help"],
            capture_output=True,
            text=True,
            timeout=10.0,
            env=child_environment(),
        )
    except (OSError, subprocess.SubprocessError) as exc:
        raise WorkflowError(
            "Could not check whether the local bot supports sign text; "
            "refusing to change sign text blindly."
        ) from exc
    help_text = f"{result.stdout or ''}\n{result.stderr or ''}".strip()
    if result.returncode != 0 or not help_text:
        raise WorkflowError(
            "The local bot did not answer --help clearly; "
            "refusing to change sign text blindly."
        )
    return "--signs" in help_text


def build_serve_command(
    bot: Sequence[str],
    data_dir: Path,
    map_id: str,
    addon_output: Path,
    port: int,
    remove_text: bool = False,
    signs_supported: bool | None = None,
) -> list[str]:
    command = [
        *bot,
        "local-serve",
        "--data-dir",
        str(data_dir),
        "--map-id",
        map_id,
        "--public-url-stdin",
        "--addon-output",
        str(addon_output),
        "--bind",
        f"127.0.0.1:{port}",
    ]
    if remove_text:
        command.append("--remove-text")
    elif signs_supported:
        # New backend: unchecked opts into keeping sign text explicitly.
        # Older bots have no such flag and keep text when no flag is given.
        command.append("--signs")
    return command


def validate_port(value: str | int) -> int:
    try:
        port = int(value)
    except (TypeError, ValueError) as exc:
        raise WorkflowError("Local port must be a whole number.") from exc
    if not 0 <= port <= 65535:
        raise WorkflowError("Local port must be between 0 and 65535.")
    return port


def normalize_creator_group_id(value: str | int) -> str:
    raw = str(value).strip()
    if not raw:
        return ""
    if not raw.isascii() or not raw.isdigit() or len(raw) > 20:
        raise WorkflowError("Roblox creator group ID must be a positive whole number.")
    group_id = int(raw)
    if not 1 <= group_id <= 2**64 - 1:
        raise WorkflowError("Roblox creator group ID is out of range.")
    return str(group_id)


class ProcessManager:
    """Track children and stop them server-first, then tunnel, then converter."""

    PRIORITY = {"server": 0, "tunnel": 1, "converter": 2}

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._stop_lock = threading.Lock()
        self._stopped = threading.Event()
        self._processes: dict[str, subprocess.Popen[str]] = {}
        self._stopping = threading.Event()

    @property
    def stopping(self) -> bool:
        return self._stopping.is_set()

    def start(
        self,
        name: str,
        command: Sequence[str],
        env: dict[str, str],
        stdin: int | None = None,
    ) -> subprocess.Popen[str]:
        kwargs: dict[str, object] = {
            "stdout": subprocess.PIPE,
            "stderr": subprocess.STDOUT,
            "stdin": subprocess.DEVNULL if stdin is None else stdin,
            "text": True,
            "encoding": "utf-8",
            "errors": "replace",
            "bufsize": 1,
            "env": env,
        }
        if os.name == "nt":
            kwargs["creationflags"] = getattr(subprocess, "CREATE_NO_WINDOW", 0)
        else:
            # The converter receives the API key on stdin, so it must never
            # write a core file that could contain it, and it must not inherit
            # any descriptor it has no use for.
            kwargs["preexec_fn"] = _child_launch_hardening
        with self._lock:
            if self._stopping.is_set():
                raise WorkflowCancelled("Stopped before startup finished.")
            try:
                process = subprocess.Popen([*command], **kwargs)  # type: ignore[arg-type]
            except OSError as exc:
                raise WorkflowError(f"Could not start {name}: {exc}") from exc
            self._processes[name] = process
        return process

    def remove(self, name: str, process: subprocess.Popen[str]) -> None:
        with self._lock:
            if self._processes.get(name) is process:
                self._processes.pop(name, None)

    def snapshot(self) -> dict[str, subprocess.Popen[str]]:
        with self._lock:
            return dict(self._processes)

    def stop_all(self) -> None:
        with self._stop_lock:
            if self._stopped.is_set():
                return
            self._stopping.set()
            with self._lock:
                processes = sorted(
                    self._processes.items(),
                    key=lambda item: self.PRIORITY.get(item[0], 99),
                )
            for _, process in processes:
                if process.poll() is None:
                    try:
                        process.terminate()
                    except OSError:
                        pass
            deadline = time.monotonic() + 5.0
            for _, process in processes:
                try:
                    process.wait(timeout=max(0.0, deadline - time.monotonic()))
                except subprocess.TimeoutExpired:
                    try:
                        process.kill()
                    except OSError:
                        pass
            for _, process in processes:
                try:
                    process.wait(timeout=1.0)
                except subprocess.TimeoutExpired:
                    pass
                if process.stdin is not None:
                    try:
                        process.stdin.close()
                    except (OSError, ValueError):
                        pass
            with self._lock:
                self._processes.clear()
            self._stopped.set()


@dataclass
class WorkflowOptions:
    bot_command: tuple[str, ...]
    input_path: Path
    data_dir: Path
    addon_output: Path
    root: str = ""
    api_key: str = field(default="", repr=False)
    provider: str = PROVIDER_CLOUDFLARE
    public_url: str = ""
    cloudflared_command: tuple[str, ...] = ()
    tunnel_token: str = field(default="", repr=False)
    port: int = 0
    creator_group_id: str = ""
    map_id: str = ""
    source_url: str = ""
    node_url: str = DEFAULT_NODE_URL  # empty unless the caller supplies a node
    # Safe default: text is left out unless a caller explicitly opts into the
    # newer signs backend. When on, the addon omits text and the loader hides
    # the labels but keeps the GUIs.
    remove_sign_text: bool = True
    # Set only by Maps -> Reconvert as new; the workflow queues a fresh job
    # from this existing map id and never writes the app's addon/output files.
    reconvert_source: str = ""
    # Only set for the optional operator-initiated access-code upgrade.
    node_code_prompt: Callable[[], str | None] | None = None


class LocalWorkflow:
    """Testable conversion/server/tunnel orchestration used by the GUI."""

    def __init__(
        self, options: WorkflowOptions, emit: Callable[[str, object], None]
    ) -> None:
        self.options = options
        key = (options.api_key or "").strip()
        options.api_key = key
        token = (options.tunnel_token or "").strip()
        options.tunnel_token = token
        self.emit = emit
        self._api_key = key
        self._tunnel_token = token
        # Node secrets are held only in memory and included in event redaction.
        self._node_secrets: list[str] = []
        self._node_base_url = (options.node_url or "").strip()
        # A submitted job can be cancelled through the ordinary Stop control.
        self._node_job_lock = threading.Lock()
        self._node_job_id: str | None = None
        self._node_cancel_target: tuple[str, str] | None = None
        # A ready result was emitted; a later clean Stop must keep it usable.
        self._ready_signalled = False
        self._seen_log_seqs: set[int] = set()
        # Probed once per run, only when the operator opts into sign text.
        self._signs_supported: bool | None = None
        self.events: queue.Queue[tuple[str, object]] = queue.Queue()
        self.stop_event = threading.Event()
        self.finished = threading.Event()
        self.manager = ProcessManager()
        self._readers: list[threading.Thread] = []
        self._readers_lock = threading.Lock()
        self._thread = threading.Thread(
            target=self._run, name="scprp-local-workflow", daemon=True
        )

    def start(self) -> None:
        self._thread.start()

    def _configured_node_url(self) -> str:
        """The node this run publishes to, or a clear error when none is set."""
        url = str(self.options.node_url or "").strip()
        if not url:
            raise WorkflowError(NO_NODE_CONFIGURED)
        return normalize_node_url(url)

    def stop(self) -> None:
        self.stop_event.set()
        self._cancel_node_job()
        threading.Thread(
            target=self.manager.stop_all, name="scprp-local-stop", daemon=True
        ).start()

    def _remember_node_job(self, job_id: str, base_url: str, token: str) -> None:
        with self._node_job_lock:
            self._node_job_id = job_id
            self._node_cancel_target = (base_url, token)

    def _cancel_node_job(self) -> None:
        """Delete the running node job in the background; cancellation is quiet."""
        with self._node_job_lock:
            job_id = self._node_job_id
            target = self._node_cancel_target
            secrets = tuple(self._node_secrets)
            self._node_job_id = None
            self._node_cancel_target = None
        if not job_id or target is None:
            return
        base_url, token = target

        def work() -> None:
            try:
                node_job_cancel(base_url, token, job_id, secrets)
            except Exception:
                pass  # Stop is best-effort; never surface a cancellation error.

        threading.Thread(target=work, name="scprp-node-cancel", daemon=True).start()

    def _register_node_job(self, job_id: str, base_url: str, token: str) -> None:
        """Record a job as soon as its id arrives, cancelling it if Stop won."""
        self._remember_node_job(job_id, base_url, token)
        if self.stop_event.is_set() or self.manager.stopping:
            self._cancel_node_job()

    def _wait_out_node_busy(self, busy: NodeBusy, attempt: int) -> None:
        """One bounded 429 backoff step, shared by import and reconvert."""
        if attempt >= NODE_JOB_MAX_ATTEMPTS:
            raise WorkflowError(NODE_BUSY_MESSAGE) from None
        delay = min(busy.retry_after * attempt, 30)
        self._signal("status", f"Node busy — retrying in {delay} s")
        if self.stop_event.wait(delay):
            raise WorkflowCancelled("Stopped.")

    def _run(self) -> None:
        try:
            if self.options.provider == PROVIDER_NODE:
                if self.options.reconvert_source:
                    self._run_node_reconvert()
                else:
                    self._run_node()
                return
            if self.options.map_id:
                map_meta = {"id": self.options.map_id}
                self._signal("status", "Starting local server…")
            else:
                self._signal("status", "Converting map…")
                map_meta = self._convert()
                self._signal("status", "Starting local server…")
            server, _bound, ready, ready_event = self._start_server(str(map_meta["id"]))
            self._signal("status", "Publishing HTTPS tunnel…")
            public_url = self._start_tunnel(str(_bound["bind"]))
            self._send_public_url(server, public_url)
            self._wait_ready(server, ready_event)
            self._signal("ready", ready)
            self._ready_signalled = True
            self._signal("status", "Running — keep this app open while the map loads.")
            self._monitor()
            # _monitor returns when Stop is set; that still needs the same
            # clean "Stopped." ending as a cancellation during startup.
            self._check_stop()
        except WorkflowCancelled:
            self._signal("status", "Stopped.")
        except Exception as exc:
            self._signal("error", str(exc))
        finally:
            with self._node_job_lock:
                self._node_job_id = None
                self._node_cancel_target = None
            self.manager.stop_all()
            readers_joined = self._join_readers()
            self.options.api_key = ""
            self.options.tunnel_token = ""
            if readers_joined:
                self._api_key = ""
                self._tunnel_token = ""
            self._node_secrets.clear()
            self.finished.set()
            # Stop after Ready is still a valid result: tell the GUI to keep
            # the displayed addon and its Copy/Save buttons enabled.
            self._signal(
                "stopped",
                {
                    "preserve_result": self._ready_signalled
                    and (self.stop_event.is_set() or self.manager.stopping)
                },
            )

    def _join_readers(self) -> bool:
        with self._readers_lock:
            readers = list(self._readers)
        deadline = time.monotonic() + 3.0
        for reader in readers:
            reader.join(timeout=max(0.0, deadline - time.monotonic()))
        return all(not reader.is_alive() for reader in readers)

    def _signal(self, kind: str, payload: object) -> None:
        secrets = (self._api_key, self._tunnel_token, *self._node_secrets)
        payload = redact_secrets(payload, secrets)
        self.events.put((kind, payload))
        self.emit(kind, payload)

    def _check_stop(self) -> None:
        if self.stop_event.is_set() or self.manager.stopping:
            raise WorkflowCancelled("Stopped.")

    def _emit_job_logs(self, logs: object) -> None:
        """Forward only log lines whose sequence number has not been seen."""
        fresh: list[dict[str, object]] = []
        if isinstance(logs, list):
            for item in logs:
                if not isinstance(item, dict):
                    continue
                seq = _safe_int(item.get("seq"), -1)
                text = item.get("text")
                if seq < 0 or not isinstance(text, str) or seq in self._seen_log_seqs:
                    continue
                self._seen_log_seqs.add(seq)
                fresh.append({"seq": seq, "text": text[:500]})
        if fresh:
            self._signal("joblog", fresh)

    def _convert(self) -> dict[str, object]:
        prepare_data_dir(self.options.data_dir)
        command = build_convert_command(
            self.options.bot_command,
            self.options.input_path,
            self.options.data_dir,
            self.options.root,
            self.options.creator_group_id,
            self.options.source_url,
        )
        process = self.manager.start(
            "converter", command, child_environment(), stdin=subprocess.PIPE
        )
        converted: dict[str, object] = {}

        def on_json(value: dict[str, object]) -> None:
            if value.get("event") == "progress":
                self._signal("progress", str(value.get("stage", "")))
            elif value.get("event") == "converted" and isinstance(
                value.get("map"), dict
            ):
                converted.update(value["map"])  # type: ignore[arg-type]

        reader = self._read_lines(
            process, on_json, lambda line: self._signal("log", f"[converter] {line}")
        )
        # The key is written from a one-shot holder that forgets its text as
        # soon as the pipe has it, so this thread holds no further copy.
        self._write_stdin_line(
            process, SecretText(self.options.api_key), "Roblox API key"
        )
        self.options.api_key = ""
        while process.poll() is None or reader.is_alive():
            self._check_stop()
            self.stop_event.wait(0.05)
        reader.join(timeout=1.0)
        self.manager.remove("converter", process)
        self._check_stop()
        if process.returncode != 0:
            raise WorkflowError(
                f"Conversion failed (exit code {process.returncode}). See the log."
            )
        if not converted:
            raise WorkflowError("Conversion finished without returning map metadata.")
        self._api_key = ""
        return converted

    def _activate_node(self, configured_url: str) -> dict[str, Any]:
        try:
            client_id = ensure_node_install(self.options.data_dir, configured_url)
        except OSError:
            raise WorkflowError(
                "Could not save the local install identifier. Check the data folder."
            ) from None
        self._node_secrets.append(client_id)
        prompt = self.options.node_code_prompt
        if prompt is not None:
            code = prompt()
            if not isinstance(code, str) or not code.strip():
                raise WorkflowCancelled("Node activation cancelled.")
            code = code.strip()
            self._node_secrets.append(code)
            credential = {"code": code}
        else:
            credential = {"clientId": client_id}
        try:
            activated = node_activate(
                configured_url, credential, tuple(self._node_secrets)
            )
        except NodeUnauthorized:
            if "code" in credential:
                raise WorkflowError(
                    "That access code was not accepted. Request a new one."
                ) from None
            raise WorkflowError(
                "Automatic activation was refused by the node. "
                "Use Settings → Upgrade access to try an access code."
            ) from None
        token = str(activated["token"])
        self._node_secrets.append(token)
        save_node_session(
            self.options.data_dir,
            token,
            float(activated["expiresAt"]),
            configured_url,
        )
        base = activated.get("baseUrl")
        if isinstance(base, str) and base:
            self._node_base_url = base
        return activated

    def _import_to_node(self) -> dict[str, Any]:
        configured_url = self._configured_node_url()
        session = load_node_session(self.options.data_dir, configured_url)
        if session is None or not node_session_valid(session):
            session = self._activate_node(configured_url)
        original_token = str(session["token"])
        refreshed_session: dict[str, Any] | None = None
        base_url = self._node_base_url or configured_url

        def node_secrets() -> tuple[str, ...]:
            return tuple(self._node_secrets)

        def refresh_session(reason: str) -> None:
            nonlocal session, base_url, refreshed_session
            clear_node_session(self.options.data_dir, configured_url)
            self._signal("status", reason)
            session = self._activate_node(configured_url)
            base_url = self._node_base_url or configured_url
            refreshed_session = session

        self._signal("status", "Uploading map…")
        raw = read_node_import(self.options.input_path)
        self._seen_log_seqs.clear()

        def legacy_import(token: str) -> dict[str, Any]:
            self._signal("status", "Converting on the server…")

            def upload(use_token: str) -> dict[str, Any]:
                return node_import(
                    base_url,
                    use_token,
                    raw,
                    node_secrets(),
                    self.options.remove_sign_text,
                )

            try:
                return upload(token)
            except NodeUnauthorized:
                # A session refreshed for jobs can serve the legacy fallback too.
                if refreshed_session is not None:
                    return upload(str(refreshed_session["token"]))
                refresh_session("Node session expired; activating a new one…")
                self._signal("status", "Uploading map…")
                return upload(str(session["token"]))

        attempts = 0
        refreshed = False
        job_id: str | None = None

        def on_job_id(new_job_id: str) -> None:
            # The POST can finish after Stop has already run; register and
            # cancel the job here instead of leaving it orphaned on the node.
            self._register_node_job(new_job_id, base_url, str(session["token"]))

        while job_id is None:
            self._check_stop()
            try:
                job_id = node_job_create(
                    base_url,
                    str(session["token"]),
                    raw,
                    node_secrets(),
                    self.options.remove_sign_text,
                    on_job_id=on_job_id,
                )
            except NodeUnsupported:
                # Older nodes only offer the direct /v1/import endpoint.
                return legacy_import(original_token)
            except NodeBusy as busy:
                attempts += 1
                self._wait_out_node_busy(busy, attempts)
            except NodeUnauthorized:
                if refreshed:
                    raise WorkflowError(
                        "The node rejected the session. Try again."
                    ) from None
                refreshed = True
                refresh_session("Node session expired; activating a new one…")
                self._signal("status", "Uploading map…")
        self._signal("status", "Converting on the server…")

        deadline = time.monotonic() + NODE_IMPORT_TIMEOUT
        while True:
            self._check_stop()
            try:
                status = node_job_status(
                    base_url,
                    str(session["token"]),
                    job_id,
                    node_secrets(),
                    after=max(self._seen_log_seqs) if self._seen_log_seqs else None,
                )
            except NodeUnauthorized:
                if refreshed:
                    raise WorkflowError(
                        "The node rejected the session. Try again."
                    ) from None
                refreshed = True
                refresh_session("Node session expired; activating a new one…")
                with self._node_job_lock:
                    self._node_cancel_target = (base_url, str(session["token"]))
                continue
            self._emit_job_logs(status.get("logs"))
            state = str(status.get("state") or "")
            if state in {"done", "failed"}:
                with self._node_job_lock:
                    self._node_job_id = None
                    self._node_cancel_target = None
                if state == "done":
                    completed = node_job_result(status.get("result"))
                    if status.get("cached"):
                        completed["cached"] = True
                        self._signal("status", "cached — instant import")
                    return completed
                desktop_notify(
                    "SCP:RP Map Importer", "The node could not convert the map."
                )
                raise WorkflowError(str(status.get("error") or NODE_JOB_FAILED_MESSAGE))
            self._signal("progress", status)
            if time.monotonic() >= deadline:
                raise WorkflowError("Conversion on the node timed out.")
            if self.stop_event.wait(NODE_POLL_INTERVAL):
                raise WorkflowCancelled("Stopped.")

    def _run_node_reconvert(self) -> None:
        """Queue and poll a fresh node job; leave every local file untouched."""
        source = str(self.options.reconvert_source).strip()
        if RECONVERT_SOURCE_RE.fullmatch(source) is None:
            raise WorkflowError("That map id cannot be reconverted.")
        data_dir = self.options.data_dir
        prepare_data_dir(data_dir)
        configured_url = self._configured_node_url()
        session = load_node_session(data_dir, configured_url)
        if session is None or not node_session_valid(session):
            session = self._activate_node(configured_url)
        token = str(session["token"])
        base_url = self._node_base_url or configured_url
        secrets = tuple(self._node_secrets)

        busy_attempts = 0
        session_attempts = 0

        def on_job_id(new_job_id: str) -> None:
            self._register_node_job(new_job_id, base_url, token)

        while True:
            self._check_stop()
            try:
                job_id = node_job_fresh(
                    base_url,
                    token,
                    source,
                    secrets,
                    self.options.remove_sign_text,
                    on_job_id=on_job_id,
                )
                break
            except NodeUnsupported:
                raise WorkflowError(
                    "This node does not support reconverting existing maps."
                ) from None
            except NodeBusy as busy:
                busy_attempts += 1
                self._wait_out_node_busy(busy, busy_attempts)
            except NodeUnauthorized:
                if session_attempts:
                    raise WorkflowError(
                        "The node rejected the session. Try again."
                    ) from None
                session_attempts += 1
                clear_node_session(data_dir, configured_url)
                session = self._activate_node(configured_url)
                token = str(session["token"])
                base_url = self._node_base_url or configured_url
                secrets = tuple(self._node_secrets)
        self._signal("status", "Reconverting on the server…")

        deadline = time.monotonic() + NODE_IMPORT_TIMEOUT
        refreshed = False
        while True:
            self._check_stop()
            try:
                status = node_job_status(
                    base_url,
                    token,
                    job_id,
                    secrets,
                    after=max(self._seen_log_seqs) if self._seen_log_seqs else None,
                )
            except NodeUnauthorized:
                if refreshed:
                    raise WorkflowError(
                        "The node rejected the session. Try again."
                    ) from None
                refreshed = True
                clear_node_session(data_dir, configured_url)
                session = self._activate_node(configured_url)
                token = str(session["token"])
                base_url = self._node_base_url or configured_url
                secrets = tuple(self._node_secrets)
                with self._node_job_lock:
                    self._node_cancel_target = (base_url, token)
                continue
            self._emit_job_logs(status.get("logs"))
            state = str(status.get("state") or "")
            if state in {"done", "failed"}:
                with self._node_job_lock:
                    self._node_job_id = None
                    self._node_cancel_target = None
                if state == "failed":
                    raise WorkflowError(
                        str(status.get("error") or NODE_JOB_FAILED_MESSAGE)
                    )
                completed = node_job_result(status.get("result"))
                new_token = completed.get("token")
                if isinstance(new_token, str) and new_token:
                    secrets = (*secrets, new_token)
                # Deliberately no write_private_file: the old map, addon and
                # output files stay exactly where they were. The raw addon is
                # passed unredacted, like node_serve_ready, and its secrets are
                # registered by the GUI handler.
                ready_payload: tuple[object, ...] = (
                    secrets,
                    completed["addon"],
                    completed["url"],
                    str(completed.get("id") or ""),
                )
                self.events.put(("node_reconvert_ready", ready_payload))
                self.emit("node_reconvert_ready", ready_payload)
                # This status is delivered after the ready event, so it must
                # also name the new map id instead of hiding it behind a
                # generic "new map" message.
                new_id_label = str(completed.get("id") or "") or "unnamed map"
                self._signal(
                    "status",
                    f"Reconverted as new map id {new_id_label}; "
                    "old map and addon files were kept.",
                )
                return
            self._signal("progress", status)
            if time.monotonic() >= deadline:
                raise WorkflowError("Conversion on the node timed out.")
            if self.stop_event.wait(NODE_POLL_INTERVAL):
                raise WorkflowCancelled("Stopped.")

    def _run_node(self) -> None:
        if self.options.map_id:
            raise WorkflowError(
                "Node mode imports a map file. Choose a .rbxl or .rbxlx file instead."
            )
        # Node mode writes install/session tokens into the data folder too, so
        # apply the same private-directory and Git-ignore safeguards as local mode.
        prepare_data_dir(self.options.data_dir)
        result = self._import_to_node()
        self._check_stop()
        write_private_file(self.options.addon_output, str(result["addon"]))
        map_token = result.get("token")
        if isinstance(map_token, str) and map_token:
            self._node_secrets.append(map_token)
        url = str(result["url"])
        map_id = str(result.get("id") or "node-map")
        ready: dict[str, object] = {
            "event": "ready",
            "publicUrl": url,
            "map": {
                "id": map_id,
                "name": map_id,
                "total": "?",
                "sourceParts": "?",
                "exportedParts": "?",
                "warnings": [],
            },
            "node": {"id": result.get("id"), "url": url},
        }
        if result.get("cached"):
            ready["cached"] = True
        self._signal("log", f"Published to node: {url}")
        self._signal("ready", ready)
        self._ready_signalled = True
        self._signal("status", "Published to the node.")
        desktop_notify("SCP:RP Map Importer", "Your map is ready to use.")
        self._monitor()

    def _start_server(
        self, map_id: str
    ) -> tuple[
        subprocess.Popen[str], dict[str, object], dict[str, object], threading.Event
    ]:
        signs_supported: bool | None = None
        if not self.options.remove_sign_text:
            if self._signs_supported is None:
                self._signs_supported = local_serve_supports_signs(
                    self.options.bot_command
                )
            signs_supported = self._signs_supported
        command = build_serve_command(
            self.options.bot_command,
            self.options.data_dir,
            map_id,
            self.options.addon_output,
            self.options.port,
            self.options.remove_sign_text,
            signs_supported,
        )
        process = self.manager.start(
            "server", command, child_environment(), stdin=subprocess.PIPE
        )
        bound: dict[str, object] = {}
        ready: dict[str, object] = {}
        bound_event = threading.Event()
        ready_event = threading.Event()

        def on_json(value: dict[str, object]) -> None:
            if value.get("event") == "bound":
                bound.update(value)
                bound_event.set()
            elif value.get("event") == "ready":
                ready.update(value)
                ready_event.set()

        self._read_lines(
            process, on_json, lambda line: self._signal("log", f"[server] {line}")
        )
        deadline = time.monotonic() + 30.0
        while not bound_event.is_set():
            self._check_stop()
            if process.poll() is not None:
                raise WorkflowError(
                    "The local server exited before binding. See the log."
                )
            if time.monotonic() >= deadline:
                raise WorkflowError("Timed out waiting for the local server to bind.")
            self.stop_event.wait(0.05)
        return process, bound, ready, ready_event

    def _start_tunnel(self, bind: str) -> str:
        if self.options.provider == PROVIDER_MANUAL:
            return normalize_public_url(self.options.public_url)
        if not self.options.cloudflared_command:
            raise WorkflowError(
                "cloudflared was not found. Install it or choose a public URL in Settings."
            )
        if self.options.provider == PROVIDER_NAMED:
            return self._start_named_tunnel()
        process = self.manager.start(
            "tunnel",
            [
                *self.options.cloudflared_command,
                "tunnel",
                "--config",
                cloudflared_empty_config(),
                "--no-autoupdate",
                "--loglevel",
                "info",
                "--url",
                f"http://{bind}",
            ],
            child_environment(),
        )
        found = threading.Event()
        url: list[str] = []

        def on_line(line: str) -> None:
            match = TUNNEL_URL_RE.search(line)
            if match and not url:
                url.append(match.group(0))
                found.set()
            self._signal("log", f"[tunnel] {line}")

        self._read_lines(process, lambda _value: None, on_line)
        deadline = time.monotonic() + 60.0
        while not found.is_set():
            self._check_stop()
            if process.poll() is not None:
                raise WorkflowError(
                    "cloudflared exited before publishing a URL. See the log."
                )
            if time.monotonic() >= deadline:
                raise WorkflowError(
                    "Timed out waiting for cloudflared to publish a URL."
                )
            self.stop_event.wait(0.05)
        self._signal("tunnel", url[0])
        return url[0]

    def _check_cloudflared_version(self) -> None:
        try:
            result = subprocess.run(
                [*self.options.cloudflared_command, "--version"],
                capture_output=True,
                text=True,
                timeout=10.0,
                env=child_environment(),
                creationflags=(
                    getattr(subprocess, "CREATE_NO_WINDOW", 0) if os.name == "nt" else 0
                ),
            )
        except (OSError, subprocess.TimeoutExpired) as exc:
            raise WorkflowError("Could not check the cloudflared version.") from exc
        match = re.search(r"cloudflared version (\d+)\.(\d+)\.(\d+)", result.stdout)
        if result.returncode != 0 or match is None:
            raise WorkflowError("Could not determine the cloudflared version.")
        version = tuple(int(part) for part in match.groups())
        if version < (2025, 4, 0):
            raise WorkflowError(
                "Named tunnels require cloudflared 2025.4.0 or newer for --token-file."
            )

    def _start_named_tunnel(self) -> str:
        public_url = normalize_public_url(self.options.public_url)
        if not self.options.tunnel_token:
            raise WorkflowError("Enter the Cloudflare tunnel token in Settings.")
        self._check_cloudflared_version()
        try:
            # cloudflared reads this once at startup. Keep it in private OS
            # temp storage and remove it as soon as the connector registers.
            with private_token_directory() as temporary:
                token_file = temporary / "token"
                write_private_file(token_file, self.options.tunnel_token)
                process = self.manager.start(
                    "tunnel",
                    [
                        *self.options.cloudflared_command,
                        "tunnel",
                        "--config",
                        cloudflared_empty_config(),
                        "--no-autoupdate",
                        "--loglevel",
                        "info",
                        "run",
                        "--token-file",
                        str(token_file),
                    ],
                    child_environment(),
                )
                self.options.tunnel_token = ""
                connected = threading.Event()

                def on_line(line: str) -> None:
                    if "registered tunnel connection" in line.lower():
                        connected.set()
                    self._signal("log", f"[tunnel] {line}")

                self._read_lines(process, lambda _value: None, on_line)
                deadline = time.monotonic() + 60.0
                while not connected.is_set():
                    self._check_stop()
                    if process.poll() is not None:
                        raise WorkflowError(
                            "cloudflared exited before registering the named tunnel. See the log."
                        )
                    if time.monotonic() >= deadline:
                        raise WorkflowError(
                            "Timed out waiting for the named tunnel to register."
                        )
                    self.stop_event.wait(0.05)
        finally:
            self.options.tunnel_token = ""
        self._signal("tunnel", public_url)
        return public_url

    def _write_stdin_line(
        self,
        process: subprocess.Popen[str],
        value: str | SecretText,
        description: str,
    ) -> None:
        self._check_stop()
        if process.stdin is None:
            raise WorkflowError(f"The child did not accept the {description}.")
        try:
            if isinstance(value, SecretText):
                has_value = bool(value.text())
            else:
                has_value = bool(value)
            if not has_value:
                # Nothing to send: a local conversion with no key is a normal,
                # degraded run, so the pipe is closed without writing a blank
                # line the child would read as an empty key.
                process.stdin.close()
                return
            if isinstance(value, SecretText):
                self._write_secret_line(process, value, description)
            else:
                process.stdin.write(value + "\n")
                process.stdin.flush()
            process.stdin.close()
        except (BrokenPipeError, OSError, ValueError) as exc:
            if self.stop_event.is_set() or self.manager.stopping:
                raise WorkflowCancelled("Stopped.") from exc
            raise WorkflowError(
                f"Could not send the {description} to the child: {exc}"
            ) from exc

    def _write_secret_line(
        self,
        process: subprocess.Popen[str],
        secret: SecretText,
        description: str,
    ) -> None:
        """Write a credential to the child without building a second copy.

        ``value + "\n"`` would allocate a string holding the whole key plus the
        newline, which cannot be cleared. Here the key is written straight to
        the pipe's descriptor in two syscalls — the encoding of the key alone,
        then the newline — so no string ever holds the key with a newline
        appended, and the holder releases its own text on the way out.
        """
        text = secret.text()
        try:
            if os.name == "posix":
                fd = process.stdin.fileno()
                # One UTF-8 buffer, which CPython may intern: out of reach of
                # any clearing, so it is kept to a single syscall's lifetime.
                os.write(fd, text.encode("utf-8"))
                os.write(fd, b"\n")
                return
            process.stdin.write(text)
            process.stdin.write("\n")
            process.stdin.flush()
        finally:
            secret.release()

    def _send_public_url(self, process: subprocess.Popen[str], public_url: str) -> None:
        self._write_stdin_line(process, public_url, "public URL")

    def _wait_ready(
        self, process: subprocess.Popen[str], ready_event: threading.Event
    ) -> None:
        deadline = time.monotonic() + 30.0
        while not ready_event.is_set():
            self._check_stop()
            if process.poll() is not None:
                raise WorkflowError(
                    "The local server exited before becoming ready. See the log."
                )
            if time.monotonic() >= deadline:
                raise WorkflowError("Timed out waiting for the local server.")
            self.stop_event.wait(0.05)

    def _monitor(self) -> None:
        while not self.stop_event.wait(0.2):
            for name in ("server", "tunnel"):
                process = self.manager.snapshot().get(name)
                if process is not None and process.poll() is not None:
                    raise WorkflowError(
                        f"The {name} stopped unexpectedly (exit {process.returncode}). "
                        "Start again to reconnect."
                    )

    def _read_lines(
        self,
        process: subprocess.Popen[str],
        on_json: Callable[[dict[str, object]], None],
        on_line: Callable[[str], None],
    ) -> threading.Thread:
        def read() -> None:
            assert process.stdout is not None
            try:
                for raw in process.stdout:
                    line = raw.rstrip("\r\n")
                    if not line:
                        continue
                    try:
                        value = json.loads(line)
                    except json.JSONDecodeError:
                        value = None
                    if isinstance(value, dict):
                        on_json(value)
                    else:
                        on_line(line)
            finally:
                process.stdout.close()

        thread = threading.Thread(
            target=read, name=f"scprp-{process.pid}-output", daemon=True
        )
        thread.start()
        with self._readers_lock:
            self._readers.append(thread)
        return thread


class SettingsDialog(tk.Toplevel):
    def __init__(
        self,
        parent: LocalApp,
        settings: AppSettings,
        api_key: str,
        tunnel_token: str,
    ) -> None:
        super().__init__(parent)
        self.parent_app = parent
        self.title("Settings")
        self.configure(background=BG)
        self.transient(parent)
        self.resizable(False, False)
        self.root_var = tk.StringVar(value=settings.root)
        self.key_var = tk.StringVar(value=api_key)
        self.tunnel_token_var = tk.StringVar(value=tunnel_token)
        self.provider_var = tk.StringVar(value=settings.provider)
        self.url_var = tk.StringVar(value=settings.public_url)
        self.nodes = [dict(node) for node in settings.nodes]
        self.active_node_name = settings.active_node
        self.node_name_var = tk.StringVar(value=settings.active_node)
        self.node_url_var = tk.StringVar(value=settings.active_node_url)
        self.cloudflared_var = tk.StringVar(value=settings.cloudflared_path)
        self.port_var = tk.StringVar(value=str(settings.port))
        self.data_var = tk.StringVar(value=settings.data_dir)
        self.creator_group_var = tk.StringVar(value=settings.creator_group_id)
        self.show_key_var = tk.BooleanVar(value=False)
        self.show_tunnel_token_var = tk.BooleanVar(value=False)
        # The key is an advanced, opt-in field for a local converter. Node mode
        # keeps the key on the node operator's VPS, so nothing is shown there.
        self.advanced_key_var = tk.BooleanVar(value=False)

        frame = ttk.Frame(self, padding=14)
        frame.grid(sticky="nsew")
        frame.columnconfigure(1, weight=1)
        ttk.Label(
            frame,
            text=(
                "A node ships with the app and is already selected. Add or "
                "replace one here to publish through a different node."
            ),
            style="Muted.TLabel",
        ).grid(row=0, column=0, columnspan=3, sticky="w", pady=(0, 10))
        self._entry_row(frame, 1, "Map root (optional)", self.root_var)
        # Built but not gridded: _update_fields() shows these rows only when a
        # local provider is selected AND the advanced checkbox is on.
        self.advanced_key_check = ttk.Checkbutton(
            frame,
            text=ADVANCED_KEY_LABEL,
            variable=self.advanced_key_var,
            command=self._update_fields,
        )
        self.advanced_key_help = ttk.Label(
            frame, text=ADVANCED_KEY_HELP, style="Muted.TLabel", wraplength=430
        )
        self.key_label = ttk.Label(frame, text="Roblox API key")
        self.key_entry = ttk.Entry(frame, textvariable=self.key_var, show="•")
        self.key_show = ttk.Checkbutton(
            frame, text="Show", variable=self.show_key_var, command=self._toggle_key
        )

        ttk.Label(frame, text="Tunnel").grid(
            row=6, column=0, sticky="w", padx=(0, 8), pady=5
        )
        self.provider_combo = ttk.Combobox(
            frame,
            textvariable=self.provider_var,
            values=(
                PROVIDER_CLOUDFLARE,
                PROVIDER_NAMED,
                PROVIDER_MANUAL,
                PROVIDER_NODE,
            ),
            state="readonly",
        )
        self.provider_combo.grid(row=6, column=1, columnspan=2, sticky="ew", pady=5)
        self.provider_combo.bind(
            "<<ComboboxSelected>>", lambda _event: self._update_fields()
        )
        self.url_entry = self._entry_row(
            frame, 7, "Public URL / hostname", self.url_var
        )
        ttk.Label(frame, text="cloudflared").grid(
            row=8, column=0, sticky="w", padx=(0, 8), pady=5
        )
        self.cloudflared_entry = ttk.Entry(frame, textvariable=self.cloudflared_var)
        self.cloudflared_entry.grid(row=8, column=1, sticky="ew", pady=5)
        self.cloudflared_button = ttk.Button(
            frame, text="Browse", command=self._browse_cloudflared
        )
        self.cloudflared_button.grid(row=8, column=2, padx=(8, 0))
        ttk.Label(frame, text="Tunnel token").grid(
            row=9, column=0, sticky="w", padx=(0, 8), pady=5
        )
        self.tunnel_token_entry = ttk.Entry(
            frame, textvariable=self.tunnel_token_var, show="•"
        )
        self.tunnel_token_entry.grid(row=9, column=1, sticky="ew", pady=5)
        self.tunnel_token_show = ttk.Checkbutton(
            frame,
            text="Show",
            variable=self.show_tunnel_token_var,
            command=self._toggle_tunnel_token,
        )
        self.tunnel_token_show.grid(row=9, column=2, padx=(8, 0))
        # Save-state widgets, declared before the nodes section so its first
        # refresh can already report why Save would be unavailable.
        self.save_hint_var = tk.StringVar(value="")
        self.save_hint: ttk.Label
        self.save_button: ttk.Button
        self._build_nodes_section(frame)
        self.upgrade_access_button = ttk.Button(
            frame, text="Upgrade access", command=self._upgrade_access
        )
        self.upgrade_access_button.grid(row=12, column=1, sticky="w", pady=(4, 0))
        self._entry_row(frame, 14, "Local port (0 = auto)", self.port_var)
        ttk.Label(frame, text="Data folder").grid(
            row=15, column=0, sticky="w", padx=(0, 8), pady=5
        )
        self.data_entry = ttk.Entry(frame, textvariable=self.data_var)
        self.data_entry.grid(row=15, column=1, sticky="ew", pady=5)
        ttk.Button(frame, text="Browse", command=self._browse_data).grid(
            row=15, column=2, padx=(8, 0)
        )
        buttons = ttk.Frame(frame)
        buttons.grid(row=16, column=0, columnspan=3, sticky="e", pady=(12, 0))
        # Inline reason Save is unavailable (node mode with no node yet).
        self.save_hint = ttk.Label(
            buttons, textvariable=self.save_hint_var, style="Muted.TLabel"
        )
        self.save_hint.grid(row=0, column=0, columnspan=2, sticky="w", pady=(0, 6))
        ttk.Button(buttons, text="Cancel", command=self.destroy).grid(
            row=1, column=0, padx=(0, 6)
        )
        self.save_button = ttk.Button(buttons, text="Save", command=self._save)
        self.save_button.grid(row=1, column=1)
        self._update_fields()
        self.grab_set()
        self.update_idletasks()
        _dark_title_bar(self)

    def destroy(self) -> None:
        if getattr(self, "_destroyed", False):
            return
        self.key_var.set("")
        self.tunnel_token_var.set("")
        _release_tk_variables(self)
        super().destroy()
        self._destroyed = True

    def _entry_row(
        self, parent: tk.Misc, row: int, label: str, variable: tk.StringVar
    ) -> ttk.Entry:
        ttk.Label(parent, text=label).grid(
            row=row, column=0, sticky="w", padx=(0, 8), pady=5
        )
        entry = ttk.Entry(parent, textvariable=variable)
        entry.grid(row=row, column=1, columnspan=2, sticky="ew", pady=5)
        return entry

    def _build_nodes_section(self, parent: tk.Misc) -> None:
        box = ttk.LabelFrame(parent, text="Nodes", padding=8)
        box.grid(row=11, column=0, columnspan=3, sticky="ew", pady=5)
        box.columnconfigure(1, weight=1)
        self.node_name_entry = self._entry_row(box, 0, "Node name", self.node_name_var)
        self.node_url_entry = self._entry_row(box, 1, "Node URL", self.node_url_var)
        actions = ttk.Frame(box)
        actions.grid(row=2, column=0, columnspan=3, sticky="w", pady=(2, 4))
        self.node_add_button = ttk.Button(actions, text="Add", command=self._add_node)
        self.node_add_button.grid(row=0, column=0)
        self.node_remove_button = ttk.Button(
            actions, text="Remove", command=self._remove_node
        )
        self.node_remove_button.grid(row=0, column=1, padx=(6, 0))
        self.node_apply_button = ttk.Button(
            actions, text="Apply", command=self._apply_node_edits
        )
        self.node_apply_button.grid(row=0, column=2, padx=(6, 0))
        self.node_list = ttk.Treeview(
            box, columns=("name", "url"), show="headings", height=3, selectmode="browse"
        )
        self.node_list.heading("name", text="Name")
        self.node_list.heading("url", text="URL")
        self.node_list.column("name", width=130, anchor="w")
        self.node_list.column("url", width=340, anchor="w")
        self.node_list.grid(row=3, column=0, columnspan=3, sticky="ew")
        self.node_list.bind("<<TreeviewSelect>>", lambda _e: self._on_node_pick())
        ttk.Label(
            box,
            text=(
                "Node mode only. Add your node's name and URL; publishing "
                "activates automatically. The node receives your place file to "
                "convert it."
            ),
            style="Muted.TLabel",
        ).grid(row=4, column=0, columnspan=3, sticky="w", pady=(4, 0))
        self.node_controls = (
            self.node_name_entry,
            self.node_url_entry,
            self.node_add_button,
            self.node_remove_button,
            self.node_apply_button,
        )
        self._refresh_node_list()

    def _refresh_node_list(self, select: str | None = None) -> None:
        self._syncing_nodes = True
        try:
            self.node_list.delete(*self.node_list.get_children())
            for node in self.nodes:
                self.node_list.insert(
                    "", "end", iid=node["name"], values=(node["name"], node["url"])
                )
            selected = select or self.active_node_name
            if any(node["name"] == selected for node in self.nodes):
                self.node_list.selection_set(selected)
            else:
                self.node_name_var.set("")
                self.node_url_var.set("")
        finally:
            self._syncing_nodes = False
        self._update_save_state()

    def _selected_node_name(self) -> str:
        selection = self.node_list.selection()
        return str(selection[0]) if selection else ""

    def _selected_node(self) -> dict[str, str] | None:
        return find_node(self.nodes, self._selected_node_name())

    def _on_node_pick(self) -> None:
        if getattr(self, "_syncing_nodes", False):
            return
        node = self._selected_node()
        if node is not None:
            self.node_name_var.set(node["name"])
            self.node_url_var.set(node["url"])

    def _validated_node(self) -> dict[str, str]:
        name = self.node_name_var.get().strip()
        raw_url = self.node_url_var.get().strip()
        if not name or not raw_url:
            raise WorkflowError("Enter a name and URL for the node.")
        return parse_node_entries([{"name": name, "url": raw_url}], strict=True)[0]

    def _ensure_unique_node(
        self, node: dict[str, str], *, ignore_name: str | None = None
    ) -> None:
        for existing in self.nodes:
            if ignore_name is not None and existing["name"] == ignore_name:
                continue
            if existing["name"].casefold() == node["name"].casefold():
                raise WorkflowError(f"The node name '{node['name']}' is already used.")
            if existing["url"].casefold() == node["url"].casefold():
                raise WorkflowError("That node URL is already used.")

    def _add_node(self, *, report: bool = True) -> None:
        try:
            node = self._validated_node()
            self._ensure_unique_node(node)
        except WorkflowError as exc:
            if report:
                messagebox.showerror("Invalid node", str(exc), parent=self)
                return
            raise
        self.nodes.append(node)
        self.active_node_name = node["name"]
        self._refresh_node_list(node["name"])

    def _apply_node_edits(self, *, report: bool = True) -> None:
        try:
            selected = self._selected_node()
            if selected is None:
                raise WorkflowError("Select a node to edit.")
            node = self._validated_node()
            self._ensure_unique_node(node, ignore_name=selected["name"])
        except WorkflowError as exc:
            if report:
                messagebox.showerror("Invalid node", str(exc), parent=self)
                return
            raise
        old_name = selected["name"]
        selected.update(node)
        if self.active_node_name == old_name:
            self.active_node_name = node["name"]
        self._refresh_node_list(node["name"])

    def _remove_node(self) -> None:
        name = self._selected_node_name()
        if not name:
            messagebox.showerror(
                "Invalid node", "Select a node to remove.", parent=self
            )
            return
        self.nodes = [node for node in self.nodes if node["name"] != name]
        if self.active_node_name == name:
            # No node left is fine: the app then asks for one before publishing.
            self.active_node_name = self.nodes[0]["name"] if self.nodes else ""
        active = find_node(self.nodes, self.active_node_name)
        if active is not None:
            self.node_name_var.set(active["name"])
            self.node_url_var.set(active["url"])
        elif not self.nodes:
            self.node_name_var.set("")
            self.node_url_var.set("")
        self._refresh_node_list()

    def _apply_pending_node_edits(self, *, report: bool = True) -> None:
        name = self.node_name_var.get().strip()
        url = self.node_url_var.get().strip()
        selected = self._selected_node()
        if selected is None:
            if name or url:
                self._add_node(report=report)
            return
        if name == selected["name"] and url == selected["url"]:
            return
        self._apply_node_edits(report=report)

    def _adopt_pending_node(self) -> bool:
        """Apply a node typed or edited in this dialog.

        A fresh install now ships with a node selected, so a user who points
        the URL field at their own node expects Save to keep it: the pending
        edit is applied whether or not an entry is selected. With nothing
        selected and no URL typed there is nothing to adopt.
        """
        if self._selected_node() is None:
            url = self.node_url_var.get().strip()
            if not url:
                return False
            if not self.node_name_var.get().strip():
                self.node_name_var.set(self._free_node_name())
            self._apply_pending_node_edits(report=False)
            return True
        self._apply_pending_node_edits(report=False)
        return True

    def _free_node_name(self) -> str:
        used = {node["name"].casefold() for node in self.nodes}
        if DEFAULT_NODE_NAME.casefold() not in used:
            return DEFAULT_NODE_NAME
        index = 2
        while f"{DEFAULT_NODE_NAME} {index}".casefold() in used:
            index += 1
        return f"{DEFAULT_NODE_NAME} {index}"

    def _update_save_state(self) -> None:
        """Disable Save with an inline hint while node mode has no node."""
        hint = getattr(self, "save_hint", None)
        button = getattr(self, "save_button", None)
        if hint is None or button is None:
            return  # still building the dialog
        reason = self._node_requirement()
        if reason:
            self.save_hint_var.set(reason)
            hint.grid()
            button.configure(state="disabled")
        else:
            self.save_hint_var.set("")
            hint.grid_remove()
            button.configure(state="normal")

    def _node_requirement(self) -> str:
        """The inline reason Save is off, or "" when this dialog can save."""
        if self.provider_var.get() != PROVIDER_NODE:
            return ""
        if self._selected_node() is not None:
            return ""
        if self.node_url_var.get().strip():
            return ""  # Save adopts it, naming it if the name is empty.
        return "Add a node: enter a name and URL, or just a URL to name one for you."

    def _toggle_key(self) -> None:
        self.key_entry.configure(show="" if self.show_key_var.get() else "•")

    def api_key_advanced(self) -> bool:
        """True when the advanced key control applies to the chosen provider.

        The key is only offered for a local converter. Node conversion uploads
        nothing from this PC with a key of its own, so offering one there would
        invite users to hand a key to a path that never reads it.
        """
        return self.provider_var.get() != PROVIDER_NODE

    def restoring_api_key(self) -> bool:
        """The key field is in use right now: a local provider, advanced on."""
        return self.api_key_advanced() and self.advanced_key_var.get()

    def _update_key_fields(self) -> None:
        """Show the advanced control for a local provider; the key only when on."""
        if self.api_key_advanced():
            self.advanced_key_check.grid(
                row=2, column=0, columnspan=3, sticky="w", pady=(2, 0)
            )
            self.advanced_key_help.grid(
                row=3, column=0, columnspan=3, sticky="w", pady=(0, 4)
            )
        else:
            self.advanced_key_check.grid_remove()
            self.advanced_key_help.grid_remove()
        if self.restoring_api_key():
            self.key_label.grid(row=4, column=0, sticky="w", padx=(0, 8), pady=5)
            self.key_entry.grid(row=4, column=1, sticky="ew", pady=5)
            self.key_show.grid(row=4, column=2, padx=(8, 0))
        else:
            self.key_label.grid_remove()
            self.key_entry.grid_remove()
            self.key_show.grid_remove()

    def _toggle_tunnel_token(self) -> None:
        self.tunnel_token_entry.configure(
            show="" if self.show_tunnel_token_var.get() else "•"
        )

    def _update_fields(self) -> None:
        provider = self.provider_var.get()
        manual = provider == PROVIDER_MANUAL
        named = provider == PROVIDER_NAMED
        node = provider == PROVIDER_NODE
        offline = manual or node
        if node:
            # Switching back to the node drops any key typed for local
            # conversion, so nothing stale is left hidden in the field.
            self.key_var.set("")
            self.show_key_var.set(False)
            self.advanced_key_var.set(False)
            self.key_entry.configure(show="•")
        self._update_key_fields()
        self.url_entry.configure(state="normal" if manual or named else "disabled")
        for control in self.node_controls:
            control.configure(state="normal" if node else "disabled")
        self.upgrade_access_button.configure(state="normal" if node else "disabled")
        self.cloudflared_entry.configure(state="disabled" if offline else "normal")
        self.cloudflared_button.configure(state="disabled" if offline else "normal")
        self.tunnel_token_entry.configure(state="normal" if named else "disabled")
        self.tunnel_token_show.configure(state="normal" if named else "disabled")
        self._update_save_state()

    def _browse_cloudflared(self) -> None:
        path = filedialog.askopenfilename(
            parent=self,
            title="Find cloudflared",
            filetypes=[
                ("cloudflared", "cloudflared cloudflared.exe"),
                ("Executables", "*.*"),
            ],
        )
        if path:
            self.cloudflared_var.set(path)

    def _browse_data(self) -> None:
        path = filedialog.askdirectory(parent=self, title="Choose local data folder")
        if path:
            self.data_var.set(path)

    def _upgrade_access(self) -> None:
        """Operator-only code entry; save the current settings, then prompt."""
        if self.provider_var.get() != PROVIDER_NODE:
            return
        self._save()
        if self.winfo_exists():
            return  # saving failed and reported its own error
        self.parent_app._upgrade_node_access()

    def _save(self) -> None:
        try:
            port = validate_port(self.port_var.get())
            creator_group_id = normalize_creator_group_id(self.creator_group_var.get())
            if not self.data_var.get().strip():
                raise WorkflowError("Choose a local data folder.")
            provider = self.provider_var.get()
            if provider in {PROVIDER_MANUAL, PROVIDER_NAMED}:
                if port == 0:
                    raise WorkflowError(
                        "Manual and named tunnel modes need a fixed local port."
                    )
                normalize_public_url(self.url_var.get())
            if provider == PROVIDER_NAMED and not self.tunnel_token_var.get().strip():
                raise WorkflowError("Enter the Cloudflare named tunnel token.")
            if provider == PROVIDER_NODE:
                self._adopt_pending_node()
                if not self.nodes:
                    raise WorkflowError(NO_NODE_CONFIGURED)
                nodes = parse_node_entries(self.nodes, strict=True)
            else:
                nodes = parse_node_entries(self.nodes)
        except WorkflowError as exc:
            messagebox.showerror("Invalid settings", str(exc), parent=self)
            return
        active = self.active_node_name
        if find_node(nodes, active) is None:
            active = nodes[0]["name"] if nodes else ""
        settings = AppSettings(
            root=self.root_var.get().strip(),
            provider=self.provider_var.get(),
            public_url=self.url_var.get().strip(),
            cloudflared_path=self.cloudflared_var.get().strip(),
            port=port,
            data_dir=self.data_var.get().strip(),
            creator_group_id=creator_group_id,
            nodes=nodes,
            active_node=active,
            node_url=find_node(nodes, active)["url"] if active else "",
            hide_onboarding=self.parent_app.settings.hide_onboarding,
        )
        api_key = self.key_var.get().strip()
        if not self.restoring_api_key():
            # Node mode, or a local provider whose advanced opt-in is off: the
            # field is hidden, so nothing typed earlier may reach a converter.
            api_key = ""
        # Below this length the log redaction cannot mask the key without also
        # masking ordinary words, and it could appear in a child's reply. A
        # real Roblox key is far longer, so this never rejects a usable one.
        if api_key and len(api_key) < MIN_REDACT_LENGTH:
            messagebox.showerror(
                "Invalid settings",
                "The Roblox API key is too short to be hidden from the log. "
                "Paste the full key.",
                parent=self,
            )
            return
        try:
            settings.save()
        except OSError as exc:
            messagebox.showerror("Could not save settings", str(exc), parent=self)
            return
        self.parent_app.apply_settings(settings, api_key, self.tunnel_token_var.get())
        self.destroy()


class OnboardingDialog(tk.Toplevel):
    """Non-modal, first-run introduction to publishing through the node."""

    def __init__(self, parent: LocalApp, settings: AppSettings) -> None:
        super().__init__(parent)
        self.parent_app = parent
        self.title("Getting started")
        self.configure(background=BG)
        self.transient(parent)  # stays above the app without grabbing the UI
        self.resizable(False, False)
        self.suppress_var = tk.BooleanVar(value=settings.hide_onboarding)

        frame = ttk.Frame(self, padding=16)
        frame.grid(sticky="nsew")
        frame.columnconfigure(0, weight=1)
        ttk.Label(frame, text="Publishing maps with SCP:RP", style="Title.TLabel").grid(
            row=0, column=0, sticky="w", pady=(0, 10)
        )
        lines = (
            "Publishing maps needs a node; this app ships with one already selected.",
            "Your node receives the place file in order to convert it.",
            "Add your own node in Settings if you would rather use a different one.",
            "Once a node is selected, publishing activates automatically.",
        )
        for row, line in enumerate(lines, start=1):
            ttk.Label(frame, text=line, wraplength=430).grid(
                row=row, column=0, sticky="w", pady=2
            )
        ttk.Checkbutton(
            frame,
            text="Don't show again",
            variable=self.suppress_var,
            command=self._persist_suppression,
        ).grid(row=5, column=0, sticky="w", pady=(12, 0))
        ttk.Button(frame, text="OK", command=self.destroy).grid(
            row=6, column=0, sticky="e", pady=(10, 0)
        )

        self.update_idletasks()
        _dark_title_bar(self)

    def _persist_suppression(self) -> None:
        settings = self.parent_app.settings
        settings.hide_onboarding = self.suppress_var.get()
        try:
            settings.save()
        except OSError as exc:
            messagebox.showerror("Could not save settings", str(exc), parent=self)

    def destroy(self) -> None:
        if getattr(self, "_destroyed", False):
            return
        _release_tk_variables(self)
        super().destroy()
        self._destroyed = True


class LocalApp(tk.Tk):
    def __init__(self, bot_command: Sequence[str]) -> None:
        super().__init__()
        try:
            cleanup_stale_token_directories()
        except OSError:
            pass
        self.dnd_available = _load_dnd(self)
        self._destroyed = False
        self.bot_command = tuple(bot_command)
        self.settings = AppSettings.load()
        self._migrate_node_files()
        self.api_key = ""
        self.tunnel_token = ""
        self.selected_path: Path | None = None
        self.addon_path: Path | None = None
        self.remove_sign_text_var = tk.BooleanVar(value=True)
        # Set only after a reconvert result; never backed by an on-disk addon.
        # The ids and scope are kept alongside the script so a later map
        # refresh, stale selection or switch to another node/provider/folder
        # cannot redirect Copy addon to a different map's addon (and token).
        self.reconvert_addon = ""
        self.reconvert_map_id = ""
        self.reconvert_source_map_id = ""
        self.reconvert_scope: tuple[str, str, str] | None = None
        # Async node replies are tagged when the request starts. A context
        # generation changes on node/provider/folder switches; a per-kind
        # serial rejects an earlier request whose reply arrives last.
        self._map_context_generation = 0
        self._request_serials: dict[str, int] = {}
        # Identity of the reconvert workflow, so its late events can be
        # recognised without disturbing a newer workflow or result.
        self._reconvert_workflow: LocalWorkflow | None = None
        self._reconvert_workflow_token: object | None = None
        self.workflow: LocalWorkflow | None = None
        self.ready = False
        self.public_url = ""
        self.onboarding: OnboardingDialog | None = None
        self.closing = False
        self.ui_events: queue.Queue[tuple[str, object]] = queue.Queue()
        # Tokens/client ids learned while managing node maps are redacted from
        # logs and emitted events, just like workflow node secrets.
        self._node_client_secrets: list[str] = []
        self._last_progress_line = ""
        self._seen_job_log_seqs: set[int] = set()
        # Node activation codes are requested on a worker thread and shown on
        # the Tk thread via these queues.
        self.node_prompt_requests: queue.Queue[
            tuple[str, threading.Event, dict[str, str | None]]
        ] = queue.Queue()
        self._node_code_dialogs: dict[tk.Toplevel, Callable[[], None]] = {}
        self.title("SCP:RP Map Importer")
        self.geometry("900x700")
        self.minsize(640, 520)
        self.columnconfigure(0, weight=1)
        self.rowconfigure(4, weight=1)
        apply_dark_theme(self)
        self._build_widgets()
        self.protocol("WM_DELETE_WINDOW", self._on_close)
        self._event_job = self.after(100, self._drain_events)
        self._maps_job = self.after(200, self._refresh_maps_later)
        self._onboarding_job = self.after(300, self._maybe_show_onboarding)
        self.update_idletasks()
        _dark_title_bar(self)

    def _refresh_maps_later(self) -> None:
        self._maps_job = None
        self._refresh_maps()

    def _migrate_node_files(self) -> None:
        """Move the old single-node credentials into the active node's entry."""
        try:
            url = self.settings.active_node_url
            if url:
                data_dir = Path(self.settings.data_dir).expanduser()
                prepare_data_dir(data_dir)
                migrate_legacy_node_state(data_dir, url)
        except (OSError, ValueError, WorkflowError):
            # Migration is optional; an invalid folder simply leaves legacy
            # files untouched instead of writing credentials into it.
            pass

    def _maybe_show_onboarding(self) -> None:
        """Introduce node publishing once, only on a fresh install."""
        self._onboarding_job = None
        if self._destroyed or self.closing:
            return
        if self.settings.provider != PROVIDER_NODE or self.settings.hide_onboarding:
            return
        if node_state_exists(
            Path(self.settings.data_dir), self.settings.active_node_url
        ):
            return
        if any(isinstance(child, OnboardingDialog) for child in self.winfo_children()):
            return
        self.onboarding = OnboardingDialog(self, self.settings)

    def _upgrade_node_access(self) -> None:
        """Operator-only code entry, opened from Settings; never asked normally."""
        if self._destroyed or self.closing or self.workflow is not None:
            return
        done = threading.Event()
        answer: dict[str, str | None] = {"code": None}
        self._show_node_code_dialog(done, answer)

        def poll() -> None:
            if self._destroyed or self.closing:
                return
            if not done.is_set():
                self.after(100, poll)
                return
            code = answer.get("code")
            if code:
                self._activate_node_with_code(code)

        self.after(100, poll)

    def _activate_node_with_code(self, code: str) -> None:
        """Exchange an optional one-time code for a stored node session."""
        try:
            base_url = self._active_node_url()
            data_dir = Path(self.settings.data_dir).expanduser()
        except (WorkflowError, ValueError) as exc:
            self.ui_events.put(("error", str(exc)))
            return
        self.status_var.set("Upgrading node access…")
        secrets = [code]

        def work() -> None:
            try:
                prepare_data_dir(data_dir)
                activated = node_activate(base_url, {"code": code}, secrets)
                token = str(activated["token"])
                secrets.append(token)
                save_node_session(
                    data_dir, token, float(activated["expiresAt"]), base_url
                )
            except NodeUnauthorized:
                self.ui_events.put(
                    ("error", "That access code was not accepted. Request a new one.")
                )
            except WorkflowError as exc:
                self.ui_events.put(("error", str(exc)))
            except Exception:
                self.ui_events.put(
                    ("error", "Could not activate the access code. Please try again.")
                )
            else:
                self.ui_events.put(("status", "Node access upgraded."))
                self.ui_events.put(
                    ("log", "Node session activated with an access code.")
                )

        threading.Thread(
            target=work, name="scprp-node-access-upgrade", daemon=True
        ).start()

    def destroy(self) -> None:
        if getattr(self, "_destroyed", False):
            return
        for attribute in ("_event_job", "_maps_job", "_onboarding_job"):
            after = getattr(self, attribute, None)
            if after is not None:
                try:
                    self.after_cancel(after)
                except tk.TclError:
                    pass
                setattr(self, attribute, None)
        while True:
            try:
                _kind, done, _answer = self.node_prompt_requests.get_nowait()
            except queue.Empty:
                break
            done.set()
        for cancel in list(self._node_code_dialogs.values()):
            try:
                cancel()
            except tk.TclError:
                pass
        self._node_code_dialogs.clear()
        for child in self.winfo_children():
            if isinstance(child, tk.Toplevel):
                child.destroy()
        self.api_key = ""
        self.tunnel_token = ""
        self._node_client_secrets.clear()
        _release_tk_variables(self)
        super().destroy()
        self._destroyed = True

    def shutdown(self) -> None:
        """Stop all children before the interpreter exits (signals/finally)."""
        workflow = self.workflow
        if workflow is not None:
            workflow.stop()
            workflow.finished.wait(timeout=10.0)
            workflow.manager.stop_all()
            self.workflow = None
            self.ready = False
        self.destroy()

    def _build_widgets(self) -> None:
        style = ttk.Style(self)
        style.configure("Title.TLabel", font=("TkDefaultFont", 18, "bold"))
        style.configure(
            "Drop.TLabel", font=("TkDefaultFont", 14, "bold"), justify="center"
        )
        style.configure("Drop.TFrame", background=SURFACE, bordercolor=BORDER)

        header = ttk.Frame(self, padding=(14, 12, 14, 6))
        header.grid(row=0, column=0, sticky="ew")
        header.columnconfigure(0, weight=1)
        ttk.Label(header, text="SCP:RP Map Importer", style="Title.TLabel").grid(
            row=0, column=0, sticky="w"
        )
        self.node_selector_var = tk.StringVar(value=self.settings.active_node)
        self.node_combo = ttk.Combobox(
            header, textvariable=self.node_selector_var, state="readonly", width=16
        )
        self.node_combo.grid(row=0, column=1, padx=(8, 0))
        self.node_combo.bind(
            "<<ComboboxSelected>>", lambda _event: self._on_node_selected()
        )
        self.url_button = ttk.Button(
            header, text="Import from URL", command=self._import_from_url
        )
        self.url_button.grid(row=0, column=2, padx=(8, 0))
        self.settings_button = ttk.Button(
            header, text="Settings", command=self._open_settings
        )
        self.settings_button.grid(row=0, column=3, padx=(8, 0))

        self.drop_frame = ttk.Frame(
            self,
            padding=14,
            relief="solid",
            borderwidth=1,
            style="Drop.TFrame",
        )
        self.drop_frame.grid(row=1, column=0, sticky="ew", padx=14, pady=6)
        self.drop_frame.columnconfigure(0, weight=1)
        self.drop_frame.rowconfigure(0, minsize=92)
        self.drop_hint = tk.StringVar(
            value=(
                "Drop .rbxl / .rbxlx here\nor click to choose a file"
                if self.dnd_available
                else "Click to choose a .rbxl / .rbxlx file"
            )
        )
        self.drop_label = ttk.Label(
            self.drop_frame,
            textvariable=self.drop_hint,
            style="Drop.TLabel",
            cursor="hand2",
        )
        self.drop_label.grid(row=0, column=0, sticky="nsew")
        self.drop_frame.bind("<Button-1>", self._choose_file)
        self.drop_label.bind("<Button-1>", self._choose_file)
        if self.dnd_available and DND_FILES is not None:
            self.drop_frame.drop_target_register(DND_FILES)
            self.drop_frame.dnd_bind("<<Drop>>", self._on_drop)

        options = ttk.Frame(self, padding=(14, 0))
        options.grid(row=2, column=0, sticky="ew")
        options.columnconfigure(1, weight=1)
        self.remove_text_check = ttk.Checkbutton(
            options,
            text="Remove sign text",
            variable=self.remove_sign_text_var,
        )
        self.remove_text_check.grid(row=0, column=0, sticky="w")
        ttk.Label(
            options, text=REMOVE_TEXT_HELP, style="Muted.TLabel", wraplength=720
        ).grid(row=0, column=1, sticky="w", padx=(12, 0))

        status = ttk.Frame(self, padding=(14, 4))
        status.grid(row=3, column=0, sticky="ew")
        status.columnconfigure(0, weight=1)
        self.status_var = tk.StringVar(value="Drop a map to begin.")
        SelectableLabel(status, textvariable=self.status_var).grid(
            row=0, column=0, sticky="w"
        )
        self.progress = ttk.Progressbar(status, mode="indeterminate", length=170)
        self.progress.grid(row=0, column=1, sticky="e")
        self.node_percent_var = tk.StringVar(value="")
        ttk.Label(status, textvariable=self.node_percent_var, width=7, anchor="e").grid(
            row=0, column=2, sticky="e", padx=(6, 0)
        )
        self.summary_var = tk.StringVar(value="")
        SelectableLabel(
            status, textvariable=self.summary_var, muted=True, height=2
        ).grid(row=1, column=0, columnspan=2, sticky="w", pady=(3, 0))

        notebook = ttk.Notebook(self)
        notebook.grid(row=4, column=0, sticky="nsew", padx=14, pady=6)
        self.notebook = notebook
        script_tab = ttk.Frame(notebook, padding=4)
        log_tab = ttk.Frame(notebook, padding=4)
        maps_tab = ttk.Frame(notebook, padding=4)
        notebook.add(script_tab, text="Addon script")
        notebook.add(log_tab, text="Log")
        notebook.add(maps_tab, text="Maps")
        commands_tab = ttk.Frame(notebook, padding=4)
        notebook.add(commands_tab, text="Commands")
        self._build_commands_tab(commands_tab)
        for tab in (script_tab, log_tab, maps_tab):
            tab.columnconfigure(0, weight=1)
            tab.rowconfigure(0, weight=1)
        maps_tab.rowconfigure(1, weight=1)
        self.maps_list = tk.Listbox(
            maps_tab,
            background=SURFACE,
            foreground=FG,
            selectbackground=SELECT,
            selectforeground=FG,
            relief="flat",
            borderwidth=0,
            highlightthickness=0,
            font=("TkFixedFont", 9),
        )
        self.maps_list.grid(row=0, column=0, columnspan=2, sticky="nsew", pady=(0, 6))
        maps_scroll = ttk.Scrollbar(
            maps_tab, orient="vertical", command=self.maps_list.yview
        )
        maps_scroll.grid(row=0, column=2, sticky="ns", pady=(0, 6))
        self.maps_list.configure(yscrollcommand=maps_scroll.set)
        maps_actions = ttk.Frame(maps_tab)
        maps_actions.grid(row=1, column=0, columnspan=3, sticky="ew")
        ttk.Button(maps_actions, text="Refresh", command=self._refresh_maps).grid(
            row=0, column=0
        )
        self.serve_map_button = ttk.Button(
            maps_actions,
            text="Serve selected",
            command=self._serve_selected_map,
            state="disabled",
        )
        self.serve_map_button.grid(row=0, column=1, padx=(6, 0))
        self.rename_map_button = ttk.Button(
            maps_actions,
            text="Rename",
            command=self._rename_selected_map,
            state="disabled",
        )
        self.rename_map_button.grid(row=0, column=2, padx=(6, 0))
        self.copy_addon_button = ttk.Button(
            maps_actions,
            text="Copy addon",
            command=self._copy_map_addon,
            state="disabled",
        )
        self.copy_addon_button.grid(row=0, column=3, padx=(6, 0))
        self.delete_map_button = ttk.Button(
            maps_actions,
            text="Delete map",
            command=self._delete_selected_map,
            state="disabled",
        )
        self.delete_map_button.grid(row=0, column=4, padx=(6, 0))
        self.reconvert_button = ttk.Button(
            maps_actions,
            text="Reconvert as new",
            command=self._reconvert_selected_map,
            state="disabled",
        )
        self.reconvert_button.grid(row=0, column=5, padx=(6, 0))
        self.maps_list.bind("<<ListboxSelect>>", lambda _e: self._on_map_select())
        self.maps_list.bind("<Control-c>", lambda _e: self._copy_maps_selection())
        self._maps_cache: list[dict[str, object]] = []
        # A refresh result is only applied while it still describes what the
        # Maps tab shows: unknown until the first load, then ready or stale.
        self._maps_state = "unknown"
        self._maps_refresh_id = 0
        self.script_text = tk.Text(
            script_tab,
            wrap="none",
            state="disabled",
            font=("TkFixedFont", 9),
            background=SURFACE,
            foreground=FG,
            insertbackground=FG,
            selectbackground=SELECT,
            selectforeground=FG,
            relief="flat",
            borderwidth=0,
            highlightthickness=0,
        )
        script_scroll = ttk.Scrollbar(
            script_tab, orient="vertical", command=self.script_text.yview
        )
        script_horizontal = ttk.Scrollbar(
            script_tab, orient="horizontal", command=self.script_text.xview
        )
        self.script_text.configure(
            yscrollcommand=script_scroll.set, xscrollcommand=script_horizontal.set
        )
        self.script_text.grid(row=0, column=0, sticky="nsew")
        script_scroll.grid(row=0, column=1, sticky="ns")
        script_horizontal.grid(row=1, column=0, sticky="ew")
        self.log_text = tk.Text(
            log_tab,
            wrap="word",
            state="disabled",
            font=("TkFixedFont", 9),
            background=SURFACE,
            foreground=FG,
            insertbackground=FG,
            selectbackground=SELECT,
            selectforeground=FG,
            relief="flat",
            borderwidth=0,
            highlightthickness=0,
        )
        log_scroll = ttk.Scrollbar(
            log_tab, orient="vertical", command=self.log_text.yview
        )
        self.log_text.configure(yscrollcommand=log_scroll.set)
        self.log_text.grid(row=0, column=0, sticky="nsew")
        log_scroll.grid(row=0, column=1, sticky="ns")
        self.log_text.tag_configure("error", foreground=ERROR)
        self.log_text.tag_configure("success", foreground=SUCCESS)

        actions = ttk.Frame(self, padding=(14, 4, 14, 10))
        actions.grid(row=5, column=0, sticky="ew")
        self.copy_button = ttk.Button(
            actions, text="Copy script", command=self._copy_script, state="disabled"
        )
        self.copy_button.grid(row=0, column=0)
        self.save_button = ttk.Button(
            actions, text="Save .lua", command=self._save_script, state="disabled"
        )
        self.save_button.grid(row=0, column=2, padx=(6, 0))
        self.script_size_var = tk.StringVar(value="")
        self.script_size_label = ttk.Label(
            actions, textvariable=self.script_size_var, style="Muted.TLabel"
        )
        self.script_size_label.grid(row=0, column=3, padx=(10, 0))
        self.stop_button = ttk.Button(
            actions, text="Stop", command=self._stop, state="disabled"
        )
        self.stop_button.grid(row=0, column=4, padx=(6, 0))
        self.diagnostics_button = ttk.Button(
            actions, text="Diagnostics", command=self._show_diagnostics
        )
        self.diagnostics_button.grid(row=0, column=5, padx=(6, 0))
        actions.columnconfigure(6, weight=1)
        ttk.Label(
            actions,
            text="Keep this app online while SCP:RP loads the map.",
            style="Muted.TLabel",
        ).grid(row=0, column=6, padx=(14, 0), sticky="e")

        donation = ttk.Frame(self, padding=(14, 0, 14, 10))
        donation.grid(row=6, column=0, sticky="ew")
        donation.columnconfigure(0, weight=1)
        SelectableLabel(
            donation,
            text=DONATION_TEXT,
            muted=True,
            wraplength=720,
            height=2,
            accent_prefix="₿",
        ).grid(row=0, column=0, sticky="w")
        self.donation_button = ttk.Button(
            donation, text="Copy address", command=self._copy_donation_address
        )
        self.donation_button.grid(row=0, column=1, sticky="e")
        self._update_node_selector()

    def _update_node_selector(self) -> None:
        """Show the node picker only in node mode, with the current node selected."""
        names = [node["name"] for node in self.settings.nodes]
        self.node_combo.configure(values=names)
        active = (
            self.settings.active_node
            if self.settings.active_node in names
            else (names[0] if names else "")
        )
        if active and active != self.settings.active_node:
            self.settings.set_active_node(active)
        self.node_selector_var.set(active)
        if self.settings.provider == PROVIDER_NODE and names:
            self.node_combo.grid()
        else:
            self.node_combo.grid_remove()

    def _on_node_selected(self) -> None:
        name = self.node_selector_var.get()
        if name == self.settings.active_node:
            return
        if not self.settings.set_active_node(name):
            return
        try:
            self.settings.save()
        except OSError:
            messagebox.showerror(
                "Could not save settings",
                "Could not save the selected node.",
                parent=self,
            )
            return
        self._migrate_node_files()
        # A reconvert result belongs to the node it was created on: a colliding
        # id on the new node must never export the old addon/token.
        dropped = self._discard_reconvert_result(force=True)
        self._clear_stale_map_results()
        # Invalidate every async reply that started on the previous node.
        self._map_context_generation += 1
        # Invalidate any reply still in flight for the previous node.
        self._maps_refresh_id += 1
        self._maps_cache = []
        self.maps_list.delete(0, "end")
        self._refresh_maps()
        self.status_var.set(
            f"Using node: {name}" + ("; reconvert result discarded." if dropped else "")
        )

    def _copy_donation_address(self) -> None:
        self.clipboard_clear()
        self.clipboard_append(DONATION_BTC_ADDRESS)
        self.status_var.set("Bitcoin address copied.")

    def apply_settings(
        self, settings: AppSettings, api_key: str, tunnel_token: str
    ) -> None:
        previous_scope = self._map_scope()
        self.settings = settings
        self.api_key = api_key.strip()
        self.tunnel_token = tunnel_token.strip()
        self._migrate_node_files()
        self._update_node_selector()
        if self._map_scope() != previous_scope:
            dropped = self._discard_reconvert_result(force=True)
            self._clear_stale_map_results()
            self._map_context_generation += 1
            # The map-list reply path validates only a refresh id and the
            # provider/node, not the data folder. Drop the old list and bump
            # that id here as _on_node_selected does, so an in-flight reply
            # from the previous folder cannot repaint the new list.
            self._maps_refresh_id += 1
            self._maps_cache = []
            self.maps_list.delete(0, "end")
            self.status_var.set(
                "Map source changed; reconvert result discarded."
                if dropped
                else "Map source changed."
            )
        self.after(0, self._refresh_maps)

    def _redact_payload(self, payload: object) -> object:
        secrets = [self.api_key, self.tunnel_token, *self._node_client_secrets]
        if self.workflow is not None:
            secrets.extend(
                (
                    self.workflow._api_key,
                    self.workflow._tunnel_token,
                    *self.workflow._node_secrets,
                )
            )
        return redact_secrets(payload, secrets)

    def _build_commands_tab(self, tab: "ttk.Frame") -> None:
        """Read-only reference for the in-game addon commands."""
        tab.columnconfigure(0, weight=1)
        intro = (
            "In game, open :addoncommands for the Map: buttons listed below "
            "(ten are registered). Press Map: load/resume to start or resume; "
            "Map: go to map takes the id shown in the app's Maps tab."
        )
        SelectableLabel(tab, text=intro, muted=True, wraplength=720, height=2).grid(
            row=0, column=0, sticky="w", pady=(0, 6)
        )
        caveat = (
            "Real-host caveat: whether all ten registrations appear is "
            "unverified — a host may keep only one command or overwrite "
            "earlier ones. The original load/resume button with typed actions, "
            "and the !map chat commands below (which need a host that exposes "
            "the undocumented chatted event), remain as fallbacks."
        )
        SelectableLabel(tab, text=caveat, muted=True, wraplength=720, height=3).grid(
            row=1, column=0, sticky="w", pady=(0, 6)
        )
        tree = ttk.Treeview(
            tab, columns=("command", "what"), show="headings", height=12
        )
        tree.heading("command", text="Command")
        tree.heading("what", text="What it does")
        tree.column("command", width=210, stretch=False)
        tree.column("what", width=520, stretch=True)
        for name, command, detail in ADDON_COMMANDS:
            tree.insert("", "end", values=(command, f"{name}: {detail}"))
        tree.grid(row=2, column=0, sticky="nsew")
        scroll = ttk.Scrollbar(tab, orient="vertical", command=tree.yview)
        scroll.grid(row=2, column=1, sticky="ns")
        tree.configure(yscrollcommand=scroll.set)
        tab.rowconfigure(2, weight=1)
        self.commands_tree = tree

    def _open_settings(self) -> None:
        if self.workflow is not None:
            return
        SettingsDialog(self, self.settings, self.api_key, self.tunnel_token)

    def _prompt_node_code(self) -> str | None:
        """Ask a worker's activation code on the Tk thread, blocking the worker."""
        done = threading.Event()
        answer: dict[str, str | None] = {"code": None}
        self.node_prompt_requests.put(("open", done, answer))
        deadline = time.monotonic() + 300.0
        while not done.wait(0.2):
            workflow = self.workflow
            if (
                self._destroyed
                or self.closing
                or workflow is None
                or workflow.stop_event.is_set()
                or time.monotonic() >= deadline
            ):
                done.set()
                self.node_prompt_requests.put(("close", done, answer))
                return None
        return answer["code"]

    def _show_node_code_dialog(
        self, done: threading.Event, answer: dict[str, str | None]
    ) -> None:
        if self._destroyed or self.closing:
            done.set()
            return
        dialog = tk.Toplevel(self)
        dialog.title("Node activation")
        dialog.configure(background=BG)
        dialog.transient(self)
        dialog.resizable(False, False)
        frame = ttk.Frame(dialog, padding=14)
        frame.grid(sticky="nsew")
        ttk.Label(frame, text="Enter the one-time code for the SCP:RP node:").grid(
            row=0, column=0, columnspan=2, sticky="w"
        )
        code_var = tk.StringVar()
        dialog.code_var = code_var  # type: ignore[attr-defined]
        entry = ttk.Entry(frame, textvariable=code_var, show="*", width=36)
        entry.grid(row=1, column=0, columnspan=2, sticky="ew", pady=(8, 12))

        def finish(value: str | None) -> None:
            if not dialog.winfo_exists():
                return
            answer["code"] = value
            self._node_code_dialogs.pop(dialog, None)
            _release_tk_variables(dialog)
            dialog.destroy()
            done.set()

        def cancel() -> None:
            finish(None)

        ttk.Button(frame, text="Cancel", command=cancel).grid(
            row=2, column=0, sticky="w"
        )
        ttk.Button(
            frame,
            text="Activate",
            command=lambda: finish(code_var.get().strip() or None),
        ).grid(row=2, column=1, sticky="e")
        entry.bind("<Return>", lambda _event: finish(code_var.get().strip() or None))
        self._node_code_dialogs[dialog] = cancel
        dialog.protocol("WM_DELETE_WINDOW", cancel)
        entry.focus_set()
        dialog.update_idletasks()
        _dark_title_bar(dialog)

    def _on_drop(self, event: object) -> None:
        data = getattr(event, "data", "")
        if isinstance(data, (tuple, list)):
            paths = [os.fspath(path) for path in data]
        else:
            try:
                paths = self.tk.splitlist(str(data))
            except (tk.TclError, ValueError):
                paths = []
        if len(paths) != 1:
            messagebox.showerror(
                "Drop one map", "Drop exactly one .rbxl or .rbxlx file.", parent=self
            )
            return
        self._load_and_start(Path(paths[0]))

    def _choose_file(self, _event: object | None = None) -> None:
        path = filedialog.askopenfilename(
            parent=self,
            title="Choose a Roblox map",
            filetypes=[
                ("Roblox maps", "*.rbxl *.rbxlx *.rbxm *.rbxmx"),
                ("Roblox places", "*.rbxl *.rbxlx"),
                ("Roblox models", "*.rbxm *.rbxmx"),
                ("All files", "*.*"),
            ],
        )
        if path:
            self._load_and_start(Path(path))

    def _load_and_start(self, path: Path) -> None:
        if self.workflow is not None:
            self.status_var.set("Stop the current map before loading another one.")
            return
        try:
            if not path.is_file():
                raise WorkflowError("That file does not exist.")
            if path.suffix.lower() not in SUPPORTED_EXTENSIONS:
                raise WorkflowError("Choose a .rbxl, .rbxlx, .rbxm or .rbxmx file.")
            data_dir = Path(self.settings.data_dir).expanduser()
            if not self.settings.data_dir.strip():
                raise WorkflowError("Choose a data folder in Settings.")
            port = validate_port(self.settings.port)
            creator_group_id = normalize_creator_group_id(
                self.settings.creator_group_id
            )
            public_url = ""
            node_url = ""
            cloudflared_command: tuple[str, ...] = ()
            provider = self.settings.provider
            if provider not in {
                PROVIDER_CLOUDFLARE,
                PROVIDER_NAMED,
                PROVIDER_MANUAL,
                PROVIDER_NODE,
            }:
                raise WorkflowError("Choose a valid publishing provider in Settings.")
            if provider == PROVIDER_NODE:
                node_url = self._active_node_url()
            elif provider == PROVIDER_MANUAL:
                if port == 0:
                    raise WorkflowError(
                        "Set a fixed local port in Settings for public URL mode."
                    )
                public_url = normalize_public_url(self.settings.public_url)
            else:
                cloudflared = find_cloudflared(self.settings.cloudflared_path)
                if cloudflared is None:
                    raise WorkflowError(
                        "cloudflared was not found. Install it, browse to it in Settings, "
                        "or choose public URL mode."
                    )
                cloudflared_command = (str(cloudflared),)
                if provider == PROVIDER_NAMED:
                    if port == 0:
                        raise WorkflowError(
                            "Set the fixed local port used by your named tunnel ingress."
                        )
                    if not self.tunnel_token.strip():
                        raise WorkflowError(
                            "Enter the Cloudflare named tunnel token in Settings."
                        )
                    public_url = normalize_public_url(self.settings.public_url)
            addon_path = data_dir / "addons" / f"{path.stem}-scprp.lua"
            options = WorkflowOptions(
                bot_command=self.bot_command,
                input_path=path,
                data_dir=data_dir,
                addon_output=addon_path,
                root=self.settings.root,
                api_key="" if provider == PROVIDER_NODE else self.api_key,
                provider=self.settings.provider,
                public_url=public_url,
                cloudflared_command=cloudflared_command,
                tunnel_token=self.tunnel_token,
                port=port,
                creator_group_id=creator_group_id,
                node_url=node_url,
                remove_sign_text=bool(self.remove_sign_text_var.get()),
            )
        except WorkflowError as exc:
            messagebox.showerror("Cannot start", str(exc), parent=self)
            return

        self.selected_path = path
        self.addon_path = addon_path
        self.drop_hint.set(path.name)
        self.status_var.set("Starting…")
        self.summary_var.set("")
        self._clear_script()
        self._clear_text(self.log_text)
        self.notebook.select(0)
        self.ready = False
        self.workflow = LocalWorkflow(
            options, lambda kind, payload: self.ui_events.put((kind, payload))
        )
        self.api_key = ""
        self.tunnel_token = ""
        self._set_running(True)
        self._set_map_buttons(False)
        self.workflow.start()

    def _import_from_url(self) -> None:
        if self.workflow is not None:
            self.status_var.set("Stop the current map before importing another one.")
            return
        dialog = tk.Toplevel(self)
        dialog.title("Import from URL")
        dialog.configure(background=BG)
        dialog.transient(self)
        dialog.resizable(False, False)
        frame = ttk.Frame(dialog, padding=12)
        frame.pack(fill="both", expand=True)
        ttk.Label(
            frame,
            text="Direct link to a .rbxl file (Google Drive, Dropbox, etc.):",
        ).grid(row=0, column=0, columnspan=2, sticky="w")
        url_var = tk.StringVar()
        entry = ttk.Entry(frame, textvariable=url_var, width=64)
        entry.grid(row=1, column=0, columnspan=2, sticky="ew", pady=(6, 10))
        entry.focus_set()

        def confirm() -> None:
            raw = url_var.get().strip()
            try:
                parsed = urlsplit(raw)
            except ValueError as exc:
                messagebox.showerror("Invalid URL", str(exc), parent=dialog)
                return
            if parsed.scheme not in {"https", "http"} or not parsed.hostname:
                messagebox.showerror(
                    "Invalid URL",
                    "Enter an http(s) URL with a hostname.",
                    parent=dialog,
                )
                return
            if parsed.scheme == "http" and parsed.hostname not in {
                "localhost",
                "127.0.0.1",
                "::1",
            }:
                messagebox.showerror(
                    "Invalid URL", "Use HTTPS for public links.", parent=dialog
                )
                return
            if parsed.username or parsed.password:
                messagebox.showerror(
                    "Invalid URL",
                    "The URL must not contain credentials.",
                    parent=dialog,
                )
                return
            dialog.destroy()
            self._start_url_import(raw)

        ttk.Button(frame, text="Cancel", command=dialog.destroy).grid(
            row=2, column=0, sticky="w"
        )
        ttk.Button(frame, text="Import", command=confirm).grid(
            row=2, column=1, sticky="e"
        )
        entry.bind("<Return>", lambda _e: confirm())

    def _start_url_import(self, url: str) -> None:
        try:
            data_dir = Path(self.settings.data_dir).expanduser()
            if not self.settings.data_dir.strip():
                raise WorkflowError("Choose a data folder in Settings.")
            port = validate_port(self.settings.port)
            creator_group_id = normalize_creator_group_id(
                self.settings.creator_group_id
            )
            public_url = ""
            node_url = ""
            cloudflared_command: tuple[str, ...] = ()
            provider = self.settings.provider
            if provider not in {
                PROVIDER_CLOUDFLARE,
                PROVIDER_NAMED,
                PROVIDER_MANUAL,
                PROVIDER_NODE,
            }:
                raise WorkflowError("Choose a valid publishing provider in Settings.")
            if provider == PROVIDER_NODE:
                node_url = normalize_node_url(self.settings.active_node_url)
                raise WorkflowError(
                    "Node mode imports a local map file; use the file chooser or drag and drop."
                )
            elif provider == PROVIDER_MANUAL:
                if port == 0:
                    raise WorkflowError(
                        "Set a fixed local port in Settings for public URL mode."
                    )
                public_url = normalize_public_url(self.settings.public_url)
            else:
                cloudflared = find_cloudflared(self.settings.cloudflared_path)
                if cloudflared is None:
                    raise WorkflowError(
                        "cloudflared was not found. Install it, browse to it in Settings, "
                        "or choose public URL mode."
                    )
                cloudflared_command = (str(cloudflared),)
                if provider == PROVIDER_NAMED:
                    if port == 0:
                        raise WorkflowError(
                            "Set the fixed local port used by your named tunnel ingress."
                        )
                    if not self.tunnel_token.strip():
                        raise WorkflowError(
                            "Enter the Cloudflare named tunnel token in Settings."
                        )
                    public_url = normalize_public_url(self.settings.public_url)
            stem = f"url-{hashlib.sha1(url.encode('utf-8')).hexdigest()[:10]}"
            addon_path = data_dir / "addons" / f"{stem}-scprp.lua"
            options = WorkflowOptions(
                bot_command=self.bot_command,
                input_path=data_dir,
                data_dir=data_dir,
                addon_output=addon_path,
                root=self.settings.root,
                api_key="" if provider == PROVIDER_NODE else self.api_key,
                provider=self.settings.provider,
                public_url=public_url,
                cloudflared_command=cloudflared_command,
                tunnel_token=self.tunnel_token,
                port=port,
                creator_group_id=creator_group_id,
                source_url=url,
                node_url=node_url,
                remove_sign_text=bool(self.remove_sign_text_var.get()),
            )
        except WorkflowError as exc:
            messagebox.showerror("Cannot start", str(exc), parent=self)
            return
        self.selected_path = None
        self.addon_path = addon_path
        self.drop_hint.set("URL import")
        self.status_var.set("Starting…")
        self.summary_var.set("")
        self._clear_script()
        self._clear_text(self.log_text)
        self.notebook.select(0)
        self.ready = False
        self.workflow = LocalWorkflow(
            options, lambda kind, payload: self.ui_events.put((kind, payload))
        )
        self.api_key = ""
        self.tunnel_token = ""
        self._set_running(True)
        self._set_map_buttons(False)
        self.workflow.start()

    def _serve_existing_map(self, map_id: str) -> None:
        if self.workflow is not None:
            self.status_var.set("Stop the current map before serving another one.")
            return
        if not map_id:
            return
        try:
            map_id = safe_map_id(map_id)
            data_dir = Path(self.settings.data_dir).expanduser()
            if not self.settings.data_dir.strip():
                raise WorkflowError("Choose a data folder in Settings.")
            port = validate_port(self.settings.port)
            creator_group_id = normalize_creator_group_id(
                self.settings.creator_group_id
            )
            public_url = ""
            node_url = ""
            cloudflared_command: tuple[str, ...] = ()
            provider = self.settings.provider
            if provider not in {
                PROVIDER_CLOUDFLARE,
                PROVIDER_NAMED,
                PROVIDER_MANUAL,
                PROVIDER_NODE,
            }:
                raise WorkflowError("Choose a valid publishing provider in Settings.")
            if provider == PROVIDER_NODE:
                node_url = normalize_node_url(self.settings.active_node_url)
                raise WorkflowError(
                    "Node mode imports a local map file; use the file chooser or drag and drop."
                )
            elif provider == PROVIDER_MANUAL:
                if port == 0:
                    raise WorkflowError(
                        "Set a fixed local port in Settings for public URL mode."
                    )
                public_url = normalize_public_url(self.settings.public_url)
            else:
                cloudflared = find_cloudflared(self.settings.cloudflared_path)
                if cloudflared is None:
                    raise WorkflowError(
                        "cloudflared was not found. Install it, browse to it in Settings, "
                        "or choose public URL mode."
                    )
                cloudflared_command = (str(cloudflared),)
                if provider == PROVIDER_NAMED:
                    if port == 0:
                        raise WorkflowError(
                            "Set the fixed local port used by your named tunnel ingress."
                        )
                    if not self.tunnel_token.strip():
                        raise WorkflowError(
                            "Enter the Cloudflare named tunnel token in Settings."
                        )
                    public_url = normalize_public_url(self.settings.public_url)
            addon_path = data_dir / "addons" / f"{map_id}-scprp.lua"
            options = WorkflowOptions(
                bot_command=self.bot_command,
                input_path=data_dir,
                data_dir=data_dir,
                addon_output=addon_path,
                root=self.settings.root,
                api_key="" if provider == PROVIDER_NODE else self.api_key,
                provider=self.settings.provider,
                public_url=public_url,
                cloudflared_command=cloudflared_command,
                tunnel_token=self.tunnel_token,
                port=port,
                creator_group_id=creator_group_id,
                map_id=map_id,
                node_url=node_url,
                remove_sign_text=bool(self.remove_sign_text_var.get()),
            )
        except WorkflowError as exc:
            messagebox.showerror("Cannot start", str(exc), parent=self)
            return

        self.selected_path = None
        self.addon_path = addon_path
        self.drop_hint.set(f"Serving {map_id}")
        self.status_var.set("Starting…")
        self.summary_var.set("")
        self._clear_script()
        self._clear_text(self.log_text)
        self.notebook.select(0)
        self.ready = False
        self.workflow = LocalWorkflow(
            options, lambda kind, payload: self.ui_events.put((kind, payload))
        )
        self.api_key = ""
        self.tunnel_token = ""
        self._set_running(True)
        self._set_map_buttons(False)
        self.workflow.start()

    def _alias_scope_key(self, map_id: str) -> str:
        """Key an alias by provider, node identity and map id, never by name."""
        node_identity = ""
        if self.settings.provider == PROVIDER_NODE:
            node_identity = node_key(self.settings.active_node_url)
        return map_alias_key(self.settings.provider, node_identity, str(map_id))

    def _map_display_name(self, entry: dict[str, object]) -> str:
        """Show a per-user alias when set, otherwise the map's own name."""
        map_id = str(entry.get("id", ""))
        alias = self.settings.map_aliases.get(self._alias_scope_key(map_id), "")
        return str(alias or entry.get("name") or map_id)

    def _map_scope(self) -> tuple[str, str, str]:
        """Identity of the map list: provider, node and data folder."""
        node_identity = ""
        if self.settings.provider == PROVIDER_NODE:
            node_identity = node_key(self.settings.active_node_url)
        data_dir = str(Path(self.settings.data_dir).expanduser())
        return (self.settings.provider, node_identity, data_dir)

    def _new_request_tag(self, kind: str) -> tuple[int, tuple[str, str, str], int]:
        """Capture the exact map context and request serial at start time."""
        serial = self._request_serials.get(kind, 0) + 1
        self._request_serials[kind] = serial
        return (self._map_context_generation, self._map_scope(), serial)

    def _invalidate_request_kind(self, kind: str) -> None:
        """Make replies already tagged with ``kind`` stale in this context.

        Only that kind's serial advances, so successful serve/copy replies
        from the same node, provider and folder stay valid.
        """
        self._request_serials[kind] = self._request_serials.get(kind, 0) + 1

    def _request_context_valid(self, tag: object) -> bool:
        """Accept a reply from the current map context, whatever its serial.

        Node action errors are distinct events (serve/copy/delete) that share
        one event kind. Requiring the latest per-kind serial would silently
        discard every error but the last action started, so they are checked
        by context alone; generation/scope still reject replies from another
        node, provider or folder.
        """
        if not isinstance(tag, tuple) or len(tag) != 3:
            return False
        generation, scope, _serial = tag
        return generation == self._map_context_generation and scope == self._map_scope()

    def _request_tag_valid(self, kind: str, tag: object) -> bool:
        """Accept a reply only from the still-current request and context."""
        return (
            self._request_context_valid(tag)
            and isinstance(tag, tuple)
            and tag[2] == self._request_serials.get(kind, -1)
        )

    def _show_maps(
        self,
        entries: list[dict[str, object]],
        empty: str | None = None,
        *,
        mark_ready: bool = True,
    ) -> None:
        self._maps_cache = entries
        if mark_ready:
            self._maps_state = "ready"
        self.maps_list.delete(0, "end")
        for entry in entries:
            name = self._map_display_name(entry)
            if entry.get("_source") == "node":
                when = format_map_created(entry.get("created"))
                self.maps_list.insert(
                    "end",
                    f"{name}  —  {entry.get('id')}  ({when})  —  "
                    f"{entry.get('total', '?')} parts",
                )
                continue
            modified = float(entry.get("_modified", 0.0) or 0.0)
            when = (
                datetime.fromtimestamp(modified).strftime("%Y-%m-%d %H:%M")
                if modified
                else "unknown date"
            )
            self.maps_list.insert("end", f"{name}  —  {entry.get('id')}  ({when})")
        if not entries:
            self.maps_list.insert(
                "end", empty or "No published maps in this data folder yet."
            )
        self._set_map_buttons(False)
        self._keep_reconvert_selected(entries)

    def _discard_reconvert_result(
        self, status: str = "", *, map_id: str | None = None, force: bool = False
    ) -> bool:
        """Drop the in-memory reconvert addon. Never touches files or maps.

        Without ``force`` only the source/new map of the still-current scope
        may invalidate it, so deleting an unrelated map is not destructive.
        """
        if not (
            self.reconvert_addon
            or self.reconvert_map_id
            or self.reconvert_source_map_id
        ):
            return False
        if not force:
            if not self._reconvert_result_active():
                return False
            if map_id is not None and map_id not in self._reconvert_ids():
                return False
        self.reconvert_addon = ""
        self.reconvert_map_id = ""
        self.reconvert_source_map_id = ""
        self.reconvert_scope = None
        if status:
            self.status_var.set(status)
        return True

    def _invalidate_reconvert_for_map(
        self, map_id: str, *, discard: bool = False
    ) -> bool:
        """Make a reconvert for this map stale when the map is removed.

        A sent DELETE cannot be taken back; only the local result tag is
        invalidated, so a late ready cannot recreate an addon for a map that
        has just been removed. ``discard`` is used once deletion is confirmed.
        """
        if map_id not in self._reconvert_ids():
            return False
        self._invalidate_request_kind("node_reconvert_ready")
        return self._discard_reconvert_result(force=True) if discard else False

    def _reconvert_ids(self) -> set[str]:
        """Map ids the in-memory reconvert result may still be exported for."""
        return {self.reconvert_map_id, self.reconvert_source_map_id} - {""}

    def _reconvert_result_active(self) -> bool:
        """The result exists and still belongs to the current map list."""
        if not self.reconvert_addon or not self.reconvert_map_id:
            return False
        return (
            self.reconvert_scope is not None
            and self.reconvert_scope == self._map_scope()
        )

    def _reconvert_export_is_current(self) -> bool:
        """Whether the reconvert result is still the addon to export.

        The result stays exportable while the source or the freshly created
        map is selected (or no map is selectable, e.g. a failed refresh). It
        must not survive a node/provider/folder switch or hijack Copy addon
        once the user acts on a different map -- even one with a colliding id.
        """
        if not self._reconvert_result_active():
            return False
        entry = self._selected_map()
        if entry is None:
            return True
        return str(entry.get("id", "")) in self._reconvert_ids()

    def _keep_reconvert_selected(self, entries: list[dict[str, object]]) -> None:
        """Keep a just-reconverted map active when the list is repainted.

        Refreshing the list clears the listbox selection. Without this, the
        user is left looking at the old source map and Copy addon can fall back
        to that stale selection instead of the new map's in-memory addon.
        """
        if not self._reconvert_result_active():
            return
        for index, entry in enumerate(entries):
            if str(entry.get("id", "")) != self.reconvert_map_id:
                continue
            if index < self.maps_list.size():
                self.maps_list.selection_set(index)
                self.maps_list.activate(index)
                self._set_map_buttons(True)
            return
        # The node may not have published the new map in its list yet. The
        # addon is still in memory, so keep the action that exports it usable.
        self.copy_addon_button.configure(state="normal")

    def _show_maps_unavailable(self, message: str) -> None:
        """Make a failed refresh explicit; never leave stale maps selectable."""
        state = "stale" if self._maps_state in {"ready", "stale"} else "unknown"
        self._maps_state = state
        self._maps_cache = []
        self.maps_list.delete(0, "end")
        self.maps_list.insert(
            "end", f"Map list {state} — {message} Press Refresh to retry."
        )
        self._set_map_buttons(False)
        if self._reconvert_result_active():
            # A failed list refresh must not make the in-memory result
            # inaccessible: Copy addon does not depend on the list.
            self.copy_addon_button.configure(state="normal")

    def _refresh_maps(self) -> None:
        try:
            data_dir = Path(self.settings.data_dir).expanduser()
        except Exception:
            data_dir = Path(self.settings.data_dir)
        entries = list_local_maps(data_dir)
        for entry in entries:
            entry.setdefault("_source", "local")
        node_refresh = self._node_maps_refresh_needed(data_dir)
        # Local maps are only a placeholder while a node list loads; leave the
        # state alone so a failed refresh stays explicitly stale or unknown.
        self._show_maps(entries, mark_ready=not node_refresh)
        if node_refresh:
            self._start_node_maps_refresh(data_dir)

    def _node_maps_refresh_needed(self, data_dir: Path) -> bool:
        """List node maps once the node has been activated, but never start a
        fresh activation just because the Maps tab was opened."""
        if self.settings.provider != PROVIDER_NODE:
            return False
        if not (self.settings.active_node_url or "").strip():
            return False
        return node_state_exists(data_dir, self.settings.active_node_url)

    def _start_node_maps_refresh(self, data_dir: Path) -> None:
        try:
            base_url = self._active_node_url()
        except WorkflowError as exc:
            self.status_var.set(str(exc))
            return
        self.status_var.set("Loading maps from the node…")
        # Tag each request with a unique id and the exact provider/node it
        # describes. A reply that arrives after the user switched away (or
        # after a newer refresh was started) is discarded on the Tk thread.
        self._maps_refresh_id += 1
        refresh_id = self._maps_refresh_id
        target = (
            self.settings.provider,
            self.settings.active_node,
            self.settings.active_node_url,
        )

        def work() -> None:
            client = NodeClient(base_url, data_dir)
            try:
                maps = client.list_maps()
            except WorkflowError as exc:
                self.ui_events.put(
                    ("node_maps_error", (refresh_id, target, client.secrets, str(exc)))
                )
            except Exception:
                self.ui_events.put(
                    (
                        "node_maps_error",
                        (
                            refresh_id,
                            target,
                            client.secrets,
                            "Could not load maps from the node.",
                        ),
                    )
                )
            else:
                self.ui_events.put(
                    ("node_maps", (refresh_id, target, client.secrets, maps))
                )

        threading.Thread(target=work, name="scprp-node-maps", daemon=True).start()

    def _track_node_secrets(self, secrets: Sequence[str]) -> None:
        for secret in secrets:
            if secret and secret not in self._node_client_secrets:
                self._node_client_secrets.append(secret)

    def _set_map_buttons(self, enabled: bool) -> None:
        for button in (
            self.serve_map_button,
            self.rename_map_button,
            self.copy_addon_button,
            self.delete_map_button,
            self.reconvert_button,
        ):
            button.configure(state="normal" if enabled else "disabled")

    def _workflow_blocks_map_actions(self) -> bool:
        """True while an import owns the single workflow slot.

        A reconvert job deliberately allows Serve/Copy/Delete to supersede it;
        those races have their own stale-reply guards. An ordinary import or
        serve, however, must not have its map list acted on underneath it.
        """
        return (
            self.workflow is not None and self.workflow is not self._reconvert_workflow
        )

    def _map_action_blocked(self, action: str) -> bool:
        """Report and decline a map action while an import owns the workflow."""
        if not self._workflow_blocks_map_actions():
            return False
        self.status_var.set(f"Stop the current map before {action} another one.")
        return True

    def _local_entry_in_node_mode(self, entry: dict[str, object]) -> bool:
        """A listed local map must never be sent to a node endpoint."""
        return (
            self.settings.provider == PROVIDER_NODE and entry.get("_source") != "node"
        )

    def _selected_map(self) -> dict[str, object] | None:
        selection = self.maps_list.curselection()
        # A stale/unknown list has no actionable selection: acting on maps
        # from a failed refresh could serve or delete the wrong node's data.
        if self._maps_state != "ready" or not selection or not self._maps_cache:
            return None
        index = selection[0]
        return self._maps_cache[index] if index < len(self._maps_cache) else None

    def _copy_maps_selection(self) -> None:
        lines: list[str] = []
        for index in self.maps_list.curselection():
            if index < len(self._maps_cache):
                entry = self._maps_cache[index]
                lines.append(f"{self._map_display_name(entry)}  |  {entry.get('id')}")
        if not lines:
            return
        text = "\n".join(lines)
        # Node names/ids are remote data: redact operator secrets and every
        # known map token, which a node may echo inside a display name. This
        # only affects map details; exported addons keep their bearer token.
        redacted = str(self._redact_payload(text))
        tokens: list[str] = []
        for entry in self._maps_cache:
            token = str(entry.get("token") or "")
            if token and token not in tokens:
                tokens.append(token)
        redacted = str(redact_secrets(redacted, tokens))
        self.clipboard_clear()
        self.clipboard_append(redacted)
        self.status_var.set(
            "Map details copied (tokens redacted)."
            if redacted != text
            else "Map details copied."
        )

    def _on_map_select(self) -> None:
        self._set_map_buttons(self._selected_map() is not None)

    def _addon_files_for_token(self, token: str) -> list[Path]:
        data_dir = Path(self.settings.data_dir).expanduser()
        addons = data_dir / "addons"
        if not addons.is_dir() or not token:
            return []
        found: list[Path] = []
        for candidate in sorted(addons.glob("*.lua")):
            try:
                if token in candidate.read_text(encoding="utf-8"):
                    found.append(candidate)
            except (OSError, UnicodeError):
                continue
        return found

    def _copy_map_addon(self) -> None:
        if self._map_action_blocked("copying"):
            return
        if self._reconvert_export_is_current():
            # The reconverted addon exists only in memory. Export that result
            # for the new map id; never fetch the previously selected map.
            self.clipboard_clear()
            self.clipboard_append(self.reconvert_addon)
            self.status_var.set(
                f"Addon for reconverted map {self.reconvert_map_id} copied "
                "(old map files unchanged)."
            )
            return
        entry = self._selected_map()
        if entry is None:
            return
        if self._local_entry_in_node_mode(entry):
            self.status_var.set("Copy addon from the node needs a node map.")
            return
        if self.settings.provider == PROVIDER_NODE:
            self._copy_node_addon(entry)
            return
        token = str(entry.get("token", ""))
        candidates = self._addon_files_for_token(token)
        if not candidates:
            messagebox.showinfo(
                "No addon yet",
                "Serve this map once to generate its addon script.",
                parent=self,
            )
            return
        script = ""
        try:
            script = candidates[0].read_text(encoding="utf-8")
        except OSError as exc:
            messagebox.showerror("Could not read addon", str(exc), parent=self)
            return
        self.clipboard_clear()
        self.clipboard_append(
            str(redact_secrets(script, [self.api_key, self.tunnel_token]))
        )
        self.status_var.set("Addon script copied.")

    def _delete_selected_map(self) -> None:
        if self._map_action_blocked("deleting"):
            return
        entry = self._selected_map()
        if entry is None:
            return
        if self._local_entry_in_node_mode(entry):
            self.status_var.set("Deleting from the node needs a node map.")
            return
        map_id = str(entry.get("id", ""))
        name = str(entry.get("name") or map_id)
        try:
            map_id = safe_map_id(map_id)
        except WorkflowError as exc:
            messagebox.showerror("Cannot delete", str(exc), parent=self)
            return
        if self.settings.provider == PROVIDER_NODE:
            if not messagebox.askyesno(
                "Delete map",
                f"Delete '{name}' from the node? Its stored pages and addon will be removed.",
                parent=self,
            ):
                return
            self._delete_node_map(map_id)
            return
        if not messagebox.askyesno(
            "Delete map",
            f"Delete '{name}' from this PC? Its stored pages and addon will be removed.",
            parent=self,
        ):
            return
        data_dir = Path(self.settings.data_dir).expanduser()
        target = data_dir / "maps" / map_id
        if not target.is_dir():
            messagebox.showerror(
                "Cannot delete", "The map folder is missing.", parent=self
            )
            return
        token = str(entry.get("token", ""))
        addons = self._addon_files_for_token(token)
        try:
            shutil.rmtree(target)
            for addon in addons:
                addon.unlink(missing_ok=True)
        except OSError as exc:
            messagebox.showerror("Could not delete map", str(exc), parent=self)
            return
        if self.addon_path in addons:
            self.addon_path = None
        dropped = self._invalidate_reconvert_for_map(map_id, discard=True)
        self._append_log(f"Deleted local map {map_id}.", "success")
        self._refresh_maps()
        self.status_var.set(
            "Map deleted." + (" Reconvert result discarded." if dropped else "")
        )

    def _rename_selected_map(self) -> None:
        """Set a local display alias; the map id, token and source stay intact."""
        if self._map_action_blocked("renaming"):
            return
        entry = self._selected_map()
        if entry is None:
            return
        map_id = str(entry.get("id", ""))
        if not map_id:
            self.status_var.set("Cannot rename a map without an id.")
            return
        selected_id = map_id
        proposed = simpledialog.askstring(
            "Rename map",
            "Display name (leave blank to use the map's own name):",
            initialvalue=self._map_display_name(entry),
            parent=self,
        )
        if proposed is None:
            return  # Cancelled.
        alias = normalize_map_alias(proposed)
        if alias is None:
            messagebox.showerror(
                "Invalid name",
                f"Use at most {MAX_MAP_ALIAS_LENGTH} characters and no control characters.",
                parent=self,
            )
            return
        key = self._alias_scope_key(map_id)
        previous = self.settings.map_aliases.get(key)
        try:
            if alias:
                self.settings.map_aliases[key] = alias
            else:
                self.settings.map_aliases.pop(key, None)
            self.settings.save()
        except (OSError, ValueError, TypeError) as exc:
            if previous is None:
                self.settings.map_aliases.pop(key, None)
            else:
                self.settings.map_aliases[key] = previous
            messagebox.showerror("Could not save name", str(exc), parent=self)
            self.status_var.set("Could not save the map name.")
            return
        self._show_maps(self._maps_cache)
        # Rebuilding the list clears its selection; restore the renamed map so
        # its actions stay available after the alias changes.
        if selected_id and not self._reconvert_result_active():
            for index, refreshed in enumerate(self._maps_cache):
                if str(refreshed.get("id", "")) != selected_id:
                    continue
                if index < self.maps_list.size():
                    self.maps_list.selection_set(index)
                    self.maps_list.activate(index)
                break
        self._on_map_select()
        if alias:
            self.status_var.set(f"Map renamed to “{alias}”.")
            self._append_log(f"Renamed {map_id} to {alias}.", "success")
        else:
            self.status_var.set("Custom map name cleared.")
            self._append_log(f"Cleared custom name for {map_id}.", "success")

    def _reconvert_selected_map(self) -> None:
        entry = self._selected_map()
        if entry is None:
            return
        if self.workflow is not None:
            self.status_var.set("Stop the current map before reconverting another one.")
            return
        if self.settings.provider != PROVIDER_NODE or entry.get("_source") != "node":
            self.status_var.set("Reconvert as new is available for node maps only.")
            return
        map_id = str(entry.get("id", ""))
        if RECONVERT_SOURCE_RE.fullmatch(map_id) is None:
            self.status_var.set("Cannot reconvert a map with an invalid id.")
            return
        try:
            data_dir = Path(self.settings.data_dir).expanduser()
            node_url = self._active_node_url()
        except (WorkflowError, ValueError) as exc:
            self.status_var.set(str(exc))
            return
        options = WorkflowOptions(
            bot_command=self.bot_command,
            input_path=data_dir,
            data_dir=data_dir,
            addon_output=data_dir / "addons" / f"{map_id}-scprp.lua",
            provider=PROVIDER_NODE,
            node_url=node_url,
            remove_sign_text=bool(self.remove_sign_text_var.get()),
            reconvert_source=map_id,
        )
        self.reconvert_addon = ""
        self.reconvert_map_id = ""
        self.selected_path = None
        self.addon_path = None
        self.ready = False
        self._clear_script()
        self._clear_text(self.log_text)
        self.notebook.select(0)
        token = object()
        self._reconvert_workflow_token = token
        tag = (*self._new_request_tag("node_reconvert_ready"), token)

        def on_workflow_event(kind: str, payload: object) -> None:
            if kind == "node_reconvert_ready":
                payload = (
                    (tag, *payload) if isinstance(payload, tuple) else (tag, payload)
                )
            elif kind == "status":
                kind = "node_reconvert_status"
                payload = (tag, payload)
            elif kind in {"progress", "error", "joblog", "stopped"}:
                # Every late job event must be checked, not just the result.
                kind = f"node_reconvert_{kind}"
                payload = (tag, kind[15:], payload)
            self.ui_events.put((kind, payload))

        self.workflow = LocalWorkflow(options, on_workflow_event)
        self._set_running(True)
        # Set after _set_running so the running state cannot clear them.
        self._reconvert_workflow = self.workflow
        self._reconvert_workflow_token = token
        self.reconvert_source_map_id = map_id
        self.reconvert_scope = tag[1]
        self.status_var.set("Reconverting as a new map…")
        self.workflow.start()

    def _serve_selected_map(self) -> None:
        if self._map_action_blocked("serving"):
            return
        entry = self._selected_map()
        if entry is None:
            return
        if self._local_entry_in_node_mode(entry):
            self.status_var.set("Serving from the node needs a node map.")
            return
        map_id = str(entry.get("id", ""))
        if not map_id:
            return
        if self.settings.provider == PROVIDER_NODE:
            self._serve_node_map(entry, map_id)
        else:
            self._serve_existing_map(map_id)

    def _active_node_url(self) -> str:
        """The selected node's URL, or a clear error when none is configured."""
        url = str(self.settings.active_node_url or "").strip()
        if not url:
            raise WorkflowError(NO_NODE_CONFIGURED)
        return normalize_node_url(url)

    def _node_client_target(self) -> tuple[str, Path] | None:
        try:
            if not self.settings.data_dir.strip():
                raise WorkflowError("Choose a data folder in Settings.")
            base_url = self._active_node_url()
            data_dir = Path(self.settings.data_dir).expanduser()
        except WorkflowError as exc:
            messagebox.showerror("Cannot use node", str(exc), parent=self)
            return None
        return base_url, data_dir

    def _serve_node_map(self, entry: dict[str, object], map_id: str) -> None:
        try:
            map_id = safe_map_id(map_id)
        except WorkflowError as exc:
            self.status_var.set(str(exc))
            return
        target = self._node_client_target()
        if target is None:
            return
        base_url, data_dir = target
        # Serving fetches a fresh addon: a previous reconvert result must no
        # longer be the one Copy/Copy script exports.
        self.reconvert_addon = ""
        self.reconvert_map_id = ""
        self.reconvert_source_map_id = ""
        self.reconvert_scope = None
        # A reconvert job may still be in flight. Its workflow keeps the own
        # stopped event that cleans up the single workflow slot, but its
        # result/status tags must go stale: a late ready cannot resurrect the
        # old addon over the one being served here. Only this kind is bumped,
        # so older serve/copy replies in the same map context remain valid.
        self._invalidate_request_kind("node_reconvert_ready")
        # The previously ready addon is no longer shown. Keep Copy/Save off
        # until the fresh reply arrives, or they would export an empty script.
        self.ready = False
        self.copy_button.configure(state="disabled")
        self.save_button.configure(state="disabled")
        # Read Tk state on the UI thread: the worker below must not touch it.
        remove_text = bool(self.remove_sign_text_var.get())
        addon_path = data_dir / "addons" / f"{map_id}-scprp.lua"
        meta = {
            "id": map_id,
            "name": str(entry.get("name") or map_id),
            "total": entry.get("total", "?"),
        }
        counts = entry.get("issueCounts")
        if isinstance(counts, dict):
            meta["issueCounts"] = counts
        tag = self._new_request_tag("node_serve_ready")
        error_tag = self._new_request_tag("node_action_error")
        self._clear_script()
        self.status_var.set("Fetching addon from the node…")

        def work() -> None:
            client = NodeClient(base_url, data_dir)
            try:
                result = client.get_addon(map_id, remove_text=remove_text)
                write_private_file(addon_path, result["addon"])
            except WorkflowError as exc:
                self.ui_events.put(
                    ("node_action_error", (error_tag, client.secrets, str(exc)))
                )
                return
            except OSError:
                self.ui_events.put(
                    (
                        "node_action_error",
                        (error_tag, client.secrets, "Could not save the addon script."),
                    )
                )
                return
            except Exception:
                self.ui_events.put(
                    (
                        "node_action_error",
                        (error_tag, client.secrets, NODE_ADDON_ERROR_MESSAGE),
                    )
                )
                return
            self.ui_events.put(
                ("node_serve_ready", (tag, client.secrets, addon_path, result, meta))
            )

        threading.Thread(target=work, name="scprp-node-serve", daemon=True).start()

    def _copy_node_addon(self, entry: dict[str, object]) -> None:
        map_id = str(entry.get("id", ""))
        try:
            map_id = safe_map_id(map_id)
        except WorkflowError as exc:
            self.status_var.set(str(exc))
            return
        target = self._node_client_target()
        if target is None:
            return
        base_url, data_dir = target
        remove_text = bool(self.remove_sign_text_var.get())
        tag = self._new_request_tag("node_addon_copied")
        error_tag = self._new_request_tag("node_action_error")
        self.status_var.set("Fetching addon from the node…")

        def work() -> None:
            client = NodeClient(base_url, data_dir)
            try:
                result = client.get_addon(map_id, remove_text=remove_text)
            except WorkflowError as exc:
                self.ui_events.put(
                    ("node_action_error", (error_tag, client.secrets, str(exc)))
                )
                return
            except Exception:
                self.ui_events.put(
                    (
                        "node_action_error",
                        (error_tag, client.secrets, NODE_ADDON_ERROR_MESSAGE),
                    )
                )
                return
            self.ui_events.put(
                ("node_addon_copied", (tag, client.secrets, result["addon"]))
            )

        threading.Thread(target=work, name="scprp-node-copy-addon", daemon=True).start()

    def _delete_node_map(self, map_id: str) -> None:
        try:
            map_id = safe_map_id(map_id)
        except WorkflowError as exc:
            self.status_var.set(str(exc))
            return
        self._invalidate_reconvert_for_map(map_id)
        target = self._node_client_target()
        if target is None:
            return
        base_url, data_dir = target
        tag = self._new_request_tag("node_map_deleted")
        error_tag = self._new_request_tag("node_action_error")
        self.status_var.set("Deleting map from the node…")

        def work() -> None:
            client = NodeClient(base_url, data_dir)
            try:
                client.delete_map(map_id)
            except WorkflowError as exc:
                self.ui_events.put(
                    ("node_action_error", (error_tag, client.secrets, str(exc)))
                )
                return
            except Exception:
                self.ui_events.put(
                    (
                        "node_action_error",
                        (
                            error_tag,
                            client.secrets,
                            "Could not delete the map from the node.",
                        ),
                    )
                )
                return
            self.ui_events.put(("node_map_deleted", (tag, client.secrets, map_id)))

        threading.Thread(target=work, name="scprp-node-delete", daemon=True).start()

    def _clear_stale_map_results(self) -> None:
        """Drop results tied to the previous node/provider/folder."""
        self.ready = False
        self.addon_path = None
        self.selected_path = None
        self.public_url = ""
        self.summary_var.set("")
        self.drop_hint.set("")
        self._clear_script()
        self.copy_button.configure(state="disabled")
        self.save_button.configure(state="disabled")

    def _reconvert_event_valid(self, tag: object) -> bool:
        """Only events from the current reconvert workflow may change the UI."""
        return (
            isinstance(tag, tuple)
            and len(tag) == 4
            and tag[3] is self._reconvert_workflow_token
            and self._request_tag_valid("node_reconvert_ready", tag[:3])
        )

    def _finish_workflow(self, *, preserve_result: bool = False) -> None:
        """Apply a workflow's stopped event without disturbing another one.

        A stale reconvert stop may arrive after a serve has already put a
        newer addon on screen; that result and its buttons must survive.
        """
        was_ready = self.ready
        self.workflow = None
        self.ready = was_ready if preserve_result else False
        self.progress.stop()
        self._set_running(False)
        if self.reconvert_addon or self.ready:
            # The reconverted addon is in memory only; keep it exportable.
            # A newer served addon is exportable for the same reason.
            self.copy_button.configure(state="normal")
            self.save_button.configure(state="normal")
        self._on_map_select()
        self._reconvert_workflow = None
        self._reconvert_workflow_token = None
        if self.closing:
            self.destroy()

    def _has_current_result(self) -> bool:
        """A newer serve or reconvert result is already on screen."""
        return self.ready or self._reconvert_result_active()

    def _ignore_stale_node_reply(self, kind: str, secrets: Sequence[str]) -> None:
        """Register secrets for redaction, but never apply a late reply.

        A discarded reply never owned any state, so it must not clear a valid
        result that arrived later on another node or provider.
        """
        self._track_node_secrets(secrets)
        if kind in {"node_reconvert_ready", "node_serve_ready"}:
            if not self._has_current_result():
                self._clear_script()
                self.copy_button.configure(state="disabled")
                self.save_button.configure(state="disabled")
        self._append_log("Ignored a stale node reply.", "error")
        self.status_var.set("Ignored a stale node reply from another map source.")

    def _handle_node_maps_event(self, kind: str, payload: object) -> None:
        """Handle node results on the Tk thread, rejecting stale requests."""
        if kind in {
            "node_reconvert_progress",
            "node_reconvert_error",
            "node_reconvert_joblog",
            "node_reconvert_stopped",
        }:
            tag, original, data = payload  # type: ignore[misc]
            if kind == "node_reconvert_stopped":
                # Consume the stale workflow's own stop so the app never gets
                # stuck, but never disturb a newer workflow or result.
                if (
                    isinstance(tag, tuple)
                    and len(tag) == 4
                    and tag[3] is self._reconvert_workflow_token
                    and self.workflow is self._reconvert_workflow
                ):
                    # A serve started during this reconvert may already have
                    # replaced the addon on screen. Consume the stop once,
                    # but leave that newer result in place.
                    self._finish_workflow(preserve_result=self.ready)
                return
            if self._reconvert_event_valid(tag):
                self.ui_events.put((original, data))
            return
        if kind == "node_reconvert_status":
            tag, message = payload  # type: ignore[misc]
            if self._reconvert_event_valid(tag):
                self.status_var.set(str(message))
            return
        if kind == "node_reconvert_ready":
            tag, secrets, addon, url, new_id = payload  # type: ignore[misc]
            if not self._reconvert_event_valid(tag):
                self._ignore_stale_node_reply(kind, secrets)
                return
            self._track_node_secrets(secrets)
            # In-memory only: never point at or rewrite an existing addon file.
            self.reconvert_addon = str(addon)
            self.reconvert_map_id = str(new_id)
            self.reconvert_scope = tag[1]  # type: ignore[index]
            self.addon_path = None
            self.public_url = str(url)
            self._set_script_text(self.reconvert_addon)
            self.copy_button.configure(state="normal")
            self.save_button.configure(state="normal")
            label = self.reconvert_map_id or "unnamed map"
            self.status_var.set(
                f"Reconverted as new map id {label}. "
                "Old map and addon files were kept."
            )
            self._append_log(
                f"Reconverted as a new map (id {label}); "
                "old map and addon files were not changed.",
                "success",
            )
            # Pull the new map into the list; _show_maps reselects it when the
            # refreshed reply arrives instead of leaving the old map selected.
            self._refresh_maps()
            return
        if kind == "node_serve_ready":
            tag, secrets, addon_path, result, meta = payload  # type: ignore[misc]
            if not self._request_tag_valid(kind, tag):
                self._ignore_stale_node_reply(kind, secrets)
                return
            self._track_node_secrets(secrets)
            self.addon_path = addon_path
            self.selected_path = None
            self.drop_hint.set(f"Serving {meta.get('id', 'node map')}")
            map_info: dict[str, object] = {
                "id": result.get("id") or meta.get("id") or "node-map",
                "name": meta.get("name") or "Map",
                "total": meta.get("total", "?"),
                "sourceParts": "?",
                "exportedParts": "?",
                "warnings": [],
            }
            counts = meta.get("issueCounts")
            if isinstance(counts, dict):
                map_info["issueCounts"] = counts
            ready: dict[str, object] = {
                "event": "ready",
                "publicUrl": result["url"],
                "map": map_info,
                "node": {"id": result.get("id"), "url": result["url"]},
            }
            self.ui_events.put(("ready", ready))
            return
        values = payload if isinstance(payload, tuple) else (payload,)  # type: ignore[assignment]
        # List refreshes carry a refresh id and the provider/node they describe.
        tagged = kind in {"node_maps", "node_maps_error"} and len(values) == 4
        if tagged:
            refresh_id, target, secrets, data = values  # type: ignore[misc]
            self._track_node_secrets(secrets)
            current = (
                self.settings.provider,
                self.settings.active_node,
                self.settings.active_node_url,
            )
            if refresh_id != self._maps_refresh_id or target != current:
                # A reply for a node/provider no longer on screen must never
                # repaint the current map list, even if it arrives last.
                return
        else:
            if (
                kind
                in {
                    "node_addon_copied",
                    "node_map_deleted",
                    "node_action_error",
                }
                and len(values) == 3
            ):
                tag, secrets, data = values  # type: ignore[misc]
                # Errors from separate actions share this event kind but have
                # different serials; report each one. Successes keep the
                # stricter "latest request wins" check.
                valid = (
                    self._request_context_valid(tag)
                    if kind == "node_action_error"
                    else self._request_tag_valid(kind, tag)
                )
                if not valid:
                    self._ignore_stale_node_reply(kind, secrets)
                    return
            else:
                # Other node events keep a two-value shape.
                secrets, data = values  # type: ignore[misc]
            self._track_node_secrets(secrets)
        if kind == "node_maps":
            maps = data  # type: ignore[assignment]
            self._show_maps(maps, empty="No maps on the node yet.")
            self._append_log(f"Loaded {len(maps)} map(s) from the node.", "success")
            self.status_var.set(f"Loaded {len(maps)} map(s) from the node.")
        elif kind == "node_maps_error":
            message = str(self._redact_payload(str(data)))
            if tagged:
                # Only a failed list refresh makes the list stale/unknown;
                # addon/delete failures just report the error.
                self._show_maps_unavailable(message)
            self._append_log(f"Could not manage node maps: {message}", "error")
            self.status_var.set(message)
        elif kind == "node_action_error":
            message = str(self._redact_payload(str(data)))
            self._append_log(f"Could not manage node maps: {message}", "error")
            self.status_var.set(message)
        elif kind == "node_addon_copied":
            self.clipboard_clear()
            self.clipboard_append(str(data))
            self.status_var.set("Addon script copied.")
        elif kind == "node_map_deleted":
            map_id = str(data)
            dropped = self._invalidate_reconvert_for_map(map_id, discard=True)
            self._append_log(f"Deleted node map {map_id}.", "success")
            self.status_var.set(
                "Map deleted." + (" Reconvert result discarded." if dropped else "")
            )
            self._refresh_maps()

    def _show_diagnostics(self) -> None:
        lines: list[str] = []
        lines.append("SCP:RP Map Importer diagnostics")
        lines.append(f"Python: {sys.version.split()[0]} ({sys.platform})")
        lines.append(f"Bot command: {' '.join(self.bot_command)}")
        bot_path = None
        try:
            from pathlib import Path as _P

            candidate = _P(self.bot_command[0])
            bot_path = str(candidate)
        except Exception:
            bot_path = str(self.bot_command[0]) if self.bot_command else ""
        lines.append(f"Bot path: {bot_path}")
        try:
            import subprocess as _sp

            result = _sp.run(
                [str(self.bot_command[0]), "--help"],
                capture_output=True,
                text=True,
                timeout=5.0,
                env=child_environment(),
            )
            text_out = (result.stdout or result.stderr).strip().splitlines()
            lines.append(f"Bot CLI: {text_out[0][:160] if text_out else '(no output)'}")
        except Exception as exc:
            lines.append(f"Bot CLI: {exc}")
        cf = find_cloudflared(self.settings.cloudflared_path)
        lines.append(f"cloudflared: {cf if cf else 'not found'}")
        if cf is not None:
            try:
                import subprocess as _sp

                result = _sp.run(
                    [str(cf), "--version"],
                    capture_output=True,
                    text=True,
                    timeout=5.0,
                    env=child_environment(),
                )
                lines.append(
                    f"cloudflared version: {(result.stdout or result.stderr).strip()[:200]}"
                )
            except Exception as exc:
                lines.append(f"cloudflared version: {exc}")
        lines.append("Data dir: <private>")
        lines.append(f"Provider: {self.settings.provider}")
        lines.append(
            f"Node: {self.settings.active_node} — {self.settings.active_node_url}"
        )
        lines.append(f"Port setting: {self.settings.port}")
        lines.append(
            f"Maps found: {len(list_local_maps(Path(self.settings.data_dir).expanduser()))}"
        )
        addon = self.addon_path
        lines.append(f"Addon path: {addon if addon else '(none)'}")
        logs = self.log_text.get("1.0", "end-1c")
        tail = "\n".join(logs.splitlines()[-40:])
        lines.append("")
        lines.append("Recent log (last 40 lines):")
        lines.append(tail)
        text = "\n".join(lines)
        # Redact any secrets just in case.
        secrets: list[str] = [
            self.api_key,
            self.tunnel_token,
            *self._node_client_secrets,
        ]
        if self.workflow is not None:
            secrets.extend(
                [
                    self.workflow._api_key,
                    self.workflow._tunnel_token,
                    *self.workflow._node_secrets,
                ]
            )
        text = redact_diagnostics(text, secrets)
        dialog = tk.Toplevel(self)
        dialog.title("Diagnostics")
        dialog.configure(background=BG)
        dialog.transient(self)
        dialog.geometry("720x480")
        frame = ttk.Frame(dialog, padding=8)
        frame.pack(fill="both", expand=True)
        widget = tk.Text(
            frame,
            wrap="word",
            font=("TkFixedFont", 9),
            background=SURFACE,
            foreground=FG,
        )
        widget.pack(fill="both", expand=True)
        widget.insert("1.0", text)
        widget.configure(state="disabled")
        btns = ttk.Frame(frame)
        btns.pack(fill="x", pady=(6, 0))

        def copy() -> None:
            self.clipboard_clear()
            self.clipboard_append(text)
            self.status_var.set("Diagnostics copied.")

        ttk.Button(btns, text="Copy", command=copy).pack(side="left")
        ttk.Button(btns, text="Close", command=dialog.destroy).pack(side="right")

    def _stop(self) -> None:
        if self.workflow is None:
            return
        self.status_var.set("Stopping…")
        self.stop_button.configure(state="disabled")
        self.workflow.stop()

    def _set_running(self, running: bool) -> None:
        self.settings_button.configure(state="disabled" if running else "normal")
        self.url_button.configure(state="disabled" if running else "normal")
        self.node_combo.configure(state="disabled" if running else "readonly")
        self.stop_button.configure(state="normal" if running else "disabled")
        self.copy_button.configure(state="disabled")
        self.save_button.configure(state="disabled")
        self._last_progress_line = ""
        self._seen_job_log_seqs.clear()
        self.node_percent_var.set("")
        if running:
            self.reconvert_addon = ""
            self.reconvert_map_id = ""
            self.reconvert_source_map_id = ""
            self.reconvert_scope = None
            self._reconvert_workflow = None
            self._reconvert_workflow_token = None
            self.public_url = ""
            self._clear_script()
            if self.settings.provider == PROVIDER_NODE:
                self.progress.configure(mode="determinate", maximum=100, value=0)
                self.progress.stop()
                self.summary_var.set("")
            else:
                self.progress.configure(mode="indeterminate")
                self.progress.start(10)
        else:
            self.progress.stop()
            self.progress.configure(mode="indeterminate")

    def _show_node_progress(self, info: dict[str, object]) -> None:
        """Render a node job snapshot: bar, percent, stage/detail and ETA."""
        self.progress.configure(mode="determinate", maximum=100)
        if info.get("kind") == "queued":
            position = max(1, _safe_int(info.get("position"), 1))
            wait = max(0, _safe_int(info.get("waitSecs"), 0))
            self.progress["value"] = 0
            self.node_percent_var.set("Queued")
            self.status_var.set(
                f"Queued — position {position} · "
                f"{format_eta_minutes(wait, left=False)}"
            )
            line = self.status_var.get()
        else:
            percent = max(0, min(100, _safe_int(info.get("percent"), 0)))
            stage = str(info.get("stage") or "Working with the map")
            detail = str(info.get("detail") or "")
            raw_eta = info.get("etaSecs")
            eta = (
                raw_eta
                if isinstance(raw_eta, (int, float)) and not isinstance(raw_eta, bool)
                else None
            )
            eta_text = format_eta_minutes(eta)
            # Stage strings often already end with the count (e.g.
            # "Getting unions from Roblox: 19/33"); don't repeat it.
            extra = "" if not detail or detail in stage else f" ({detail})"
            self.progress["value"] = percent
            self.node_percent_var.set(f"{percent}%")
            self.status_var.set(f"{percent}% — {stage}{extra} · {eta_text}")
            line = f"{stage}{extra} · {eta_text}"
        self.summary_var.set(line)
        if line != self._last_progress_line:
            self._last_progress_line = line
            self._append_log(line)

    def _drain_events(self) -> None:
        while True:
            try:
                request, done, answer = self.node_prompt_requests.get_nowait()
            except queue.Empty:
                break
            if request == "open":
                self._show_node_code_dialog(done, answer)
            else:
                for cancel in list(self._node_code_dialogs.values()):
                    try:
                        cancel()
                    except tk.TclError:
                        pass
        try:
            while True:
                kind, payload = self.ui_events.get_nowait()
                if kind in {
                    "node_maps",
                    "node_maps_error",
                    "node_serve_ready",
                    "node_addon_copied",
                    "node_map_deleted",
                    "node_reconvert_ready",
                    "node_reconvert_status",
                    "node_reconvert_progress",
                    "node_reconvert_error",
                    "node_reconvert_joblog",
                    "node_reconvert_stopped",
                    "node_action_error",
                }:
                    self._handle_node_maps_event(kind, payload)
                    continue
                payload = self._redact_payload(payload)
                if kind == "log":
                    self._append_log(str(payload))
                elif kind == "joblog":
                    if isinstance(payload, list):
                        for item in payload:
                            if not isinstance(item, dict):
                                continue
                            seq = _safe_int(item.get("seq"), -1)
                            if seq >= 0:
                                if seq in self._seen_job_log_seqs:
                                    continue
                                self._seen_job_log_seqs.add(seq)
                            self._append_log(str(item.get("text") or ""))
                elif kind == "progress":
                    if isinstance(payload, dict):
                        self._show_node_progress(payload)
                    else:
                        self.status_var.set(str(payload))
                elif kind == "status":
                    self.status_var.set(str(payload))
                elif kind == "tunnel":
                    self._append_log(f"Public URL: {payload}", "success")
                elif kind == "ready":
                    self._show_ready(payload)  # type: ignore[arg-type]
                elif kind == "error":
                    self._append_log(f"Error: {payload}", "error")
                    self.status_var.set("Failed.")
                    messagebox.showerror("Importer error", str(payload), parent=self)
                elif kind == "stopped":
                    preserve = isinstance(payload, dict) and bool(
                        payload.get("preserve_result")
                    )
                    self._finish_workflow(preserve_result=preserve)
                    if self.closing:
                        return
        except queue.Empty:
            pass
        self._event_job = self.after(100, self._drain_events)

    def _show_ready(self, ready: dict[str, object]) -> None:
        ready = self._redact_payload(ready)  # type: ignore[assignment]
        self.ready = True
        self.public_url = str(ready.get("publicUrl", "") or "")
        try:
            script = (
                self.addon_path.read_text(encoding="utf-8") if self.addon_path else ""
            )
        except OSError as exc:
            self._append_log(f"Could not read generated addon: {exc}", "error")
            script = ""
        self._set_script_text(script)
        map_meta = ready.get("map")
        if isinstance(map_meta, dict):
            name = map_meta.get("name", "Map")
            total = map_meta.get("total", "?")
            source = map_meta.get("sourceParts", "?")
            exported = map_meta.get("exportedParts", "?")
            warnings = map_meta.get("warnings")
            warning_count = len(warnings) if isinstance(warnings, list) else 0
            quality = conversion_quality_lines(map_meta)
            self.summary_var.set(
                f"{name} — {total} parts ({source} source, {exported} exported)"
                + (f"; {warning_count} warning(s), see Log" if warning_count else "")
                + ("; conversion details in Log" if quality else "")
                + f"\n{ready.get('publicUrl', '')}"
            )
            if ready.get("cached"):
                self.summary_var.set(
                    self.summary_var.get() + "\ncached — instant import"
                )
            if isinstance(warnings, list):
                for warning in warnings:
                    self._append_log(f"Warning: {warning}")
            if quality:
                self._append_log("Conversion quality:")
                for line in quality:
                    self._append_log(f"  {line}")
        if script_size_bytes(script) > LARGE_SCRIPT_BYTES:
            existing = self.summary_var.get()
            self.summary_var.set(
                f"{existing}\n{LARGE_SCRIPT_HINT}" if existing else LARGE_SCRIPT_HINT
            )
        self.copy_button.configure(state="normal" if script else "disabled")
        self.save_button.configure(state="normal" if script else "disabled")
        self.progress.stop()
        self.progress.configure(mode="indeterminate")
        self.node_percent_var.set("")
        self._refresh_maps()
        self.notebook.select(0)
        self._append_log(
            "Ready. Copy the addon script into SCP:RP Server Addons.", "success"
        )

    def _append_log(self, line: str, tag: str | None = None) -> None:
        line = str(self._redact_payload(line))
        timestamp = datetime.now().strftime("%H:%M:%S")
        # Only follow the tail if the reader is already there. Scrolling back
        # through the log must not be undone by a new line arriving.
        top, bottom = self.log_text.yview()
        follow = bottom >= 0.98
        self.log_text.configure(state="normal")
        self.log_text.insert("end", f"{timestamp}  {line}\n", tag)
        end_line = int(self.log_text.index("end-1c").split(".")[0])
        if end_line > 5000:
            deleted = int(self.log_text.index("1500.0").split(".")[0]) - 1
            self.log_text.delete("1.0", "1500.0")
            remaining = end_line - deleted
            if remaining > 0 and not follow:
                # Keep the reader's place when old lines are trimmed away.
                moved = max(0.0, min(1.0, (top * end_line - deleted) / remaining))
                self.log_text.yview_moveto(moved)
        self.log_text.configure(state="disabled")
        if follow:
            self.log_text.yview_moveto(1.0)

    @staticmethod
    def _clear_text(widget: tk.Text) -> None:
        widget.configure(state="normal")
        widget.delete("1.0", "end")
        widget.configure(state="disabled")

    def _clear_script(self) -> None:
        """Clear the addon view and its size label before a new run."""
        self._clear_text(self.script_text)
        self.script_size_var.set("")

    def _set_script_text(self, script: str) -> None:
        """Show the addon and its UTF-8 size, without storing script state."""
        self._clear_script()
        self.script_text.configure(state="normal")
        self.script_text.insert("1.0", script)
        self.script_text.configure(state="disabled")
        self.script_size_var.set(script_size_text(script))

    def _export_script(self) -> tuple[str, str | None]:
        """Export the addon unchanged: lights keep their converted map values."""
        script = self.reconvert_addon or self.script_text.get("1.0", "end-1c")
        return script, None

    def _copy_script(self) -> None:
        if not self.ready and not self.reconvert_addon:
            return
        script, note = self._export_script()
        self.clipboard_clear()
        self.clipboard_append(script)
        self.status_var.set(
            f"Addon script copied. {note}" if note else "Addon script copied."
        )

    def _copy_public_url(self) -> None:
        if not self.ready or not self.public_url:
            return
        self.clipboard_clear()
        self.clipboard_append(self.public_url)
        self.status_var.set("Public URL copied.")

    def _save_script(self) -> None:
        if not self.ready and not self.reconvert_addon:
            return
        initial = (
            self.selected_path.stem + "-scprp.lua"
            if self.selected_path
            else "map-scprp.lua"
        )
        path = filedialog.asksaveasfilename(
            parent=self,
            title="Save addon script",
            defaultextension=".lua",
            initialfile=initial,
            filetypes=[("Lua addon", "*.lua"), ("All files", "*.*")],
        )
        if not path:
            return
        destination = Path(path)
        if find_git_root(destination) is not None:
            messagebox.showerror(
                "Unsafe save location",
                "Addon scripts contain a map bearer token. Choose a folder outside any Git repository.",
                parent=self,
            )
            return
        script, note = self._export_script()
        try:
            write_private_file(destination, script)
        except OSError as exc:
            messagebox.showerror("Could not save addon", str(exc), parent=self)
            return
        self.status_var.set(
            f"Addon script saved. {note}" if note else "Addon script saved."
        )

    def _on_close(self) -> None:
        if self.workflow is None:
            self.destroy()
            return
        if not messagebox.askyesno(
            "Stop and quit?",
            "The map server is running. Stop it and quit?",
            parent=self,
        ):
            return
        self.closing = True
        self._stop()


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Local SCP:RP map importer")
    parser.add_argument("--bot", help="Path to the Rust bot binary with local modes")
    parser.add_argument(
        "--print-bot",
        action="store_true",
        help="Print which bot binary would be used, then exit (no window)",
    )
    args = parser.parse_args(argv)
    # The window holds the API key, so its own crashes must not write a core
    # file. Done before the window exists, so no key has been read yet.
    disable_core_dumps_parent()
    bot = find_bot(args.bot)
    if args.print_bot:
        # A frozen GUI has no console, so main() calls this before opening Tk
        # and release CI uses it to prove the bundled bot is found.
        print(bot_lookup_text(bot))
        return 0 if bot is not None else 1
    if bot is None:
        print(
            "Could not find the Rust bot binary. Run ./run-local-app.sh, or pass --bot PATH.\n"
            "Build it with: cargo build --release -p bot",
            file=sys.stderr,
        )
        return 1
    app: LocalApp | None = None
    previous_term = None
    try:
        app = LocalApp((str(bot),))
        if threading.current_thread() is threading.main_thread():
            previous_term = signal.signal(signal.SIGTERM, _raise_interrupt)
        app.mainloop()
    except (tk.TclError, KeyboardInterrupt) as exc:
        if isinstance(exc, tk.TclError):
            print(f"Could not open the desktop window: {exc}", file=sys.stderr)
            return 1
    finally:
        if app is not None:
            app.shutdown()
        if previous_term is not None:
            signal.signal(signal.SIGTERM, previous_term)
    return 0


def _raise_interrupt(_signum: int, _frame: object) -> None:
    raise KeyboardInterrupt


if __name__ == "__main__":
    raise SystemExit(main())
