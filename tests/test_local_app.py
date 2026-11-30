"""Headless tests for the local desktop workflow.

Workflow tests use fake child executables and never need a display. Tk tests
run on a private Xvfb (or Xephyr) display started by this module, never on the
operator's live ``DISPLAY``; screenshots are taken from that private display.
"""

from __future__ import annotations

import contextlib
import gc
import io
import json
import os
import queue
import shutil
import stat
import subprocess
import sys
import tempfile
import threading
import time
import tkinter as tk
import tkinter.messagebox as tkinter_messagebox
import tkinter.simpledialog as tkinter_simpledialog
import unittest
import faulthandler
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from types import SimpleNamespace
from unittest import mock
import urllib.error
from urllib.parse import parse_qs, unquote, urlsplit

try:
    from PIL import Image, ImageGrab, ImageStat
except ImportError:  # pragma: no cover - Pillow is a GUI-test dependency
    Image = ImageGrab = ImageStat = None  # type: ignore[assignment]

import local_app

# Private display state. setUpModule starts the server, points DISPLAY at it,
# and tearDownModule restores the caller's DISPLAY and kills the server.
_GUI_DISPLAY: str | None = None
_GUI_SERVER: subprocess.Popen[bytes] | None = None
_GUI_SERVER_BINARY: str | None = None
_ORIGINAL_DISPLAY: str | None = None
SCREENSHOT_DIR = Path(
    os.environ.get("SCPRP_GUI_SCREENSHOT_DIR")
    or (Path(tempfile.gettempdir()) / "scprp-gui-screenshots")
)
GUI_SCREENSHOT_NAME = "local-app-headless.png"


def _find_x_server() -> tuple[str, bool] | None:
    """Return (binary, is_xvfb), preferring a standalone Xvfb server."""
    xvfb = [
        str(Path.home() / ".local" / "bin" / "Xvfb"),
        shutil.which("Xvfb") or "",
        "/usr/bin/Xvfb",
    ]
    for candidate in xvfb:
        if candidate and Path(candidate).is_file() and os.access(candidate, os.X_OK):
            return candidate, True
    # Nested fallback: Xephyr needs a parent display but still gives the tests
    # their own isolated screen and clipboard.
    xephyr = [shutil.which("Xephyr") or "", "/usr/bin/Xephyr"]
    for candidate in xephyr:
        if candidate and Path(candidate).is_file() and os.access(candidate, os.X_OK):
            return candidate, False
    return None


def _display_in_use(number: int) -> bool:
    return (Path("/tmp/.X11-unix") / f"X{number}").exists() or Path(
        f"/tmp/.X{number}-lock"
    ).exists()


GUI_STALL_TIMEOUT_DEFAULT = 120.0


def _gui_stall_timeout() -> float:
    """Per-test stall deadline in seconds (GUI_TEST_STALL_TIMEOUT; 0 disables)."""
    raw = os.environ.get("GUI_TEST_STALL_TIMEOUT", "").strip()
    if not raw:
        return GUI_STALL_TIMEOUT_DEFAULT
    try:
        return max(0.0, float(raw))
    except ValueError:
        print(f"[headless-gui] ignoring bad GUI_TEST_STALL_TIMEOUT={raw!r}")
        return GUI_STALL_TIMEOUT_DEFAULT


def _start_virtual_display() -> tuple[str, subprocess.Popen[bytes], str] | None:
    found = _find_x_server()
    if found is None:
        return None
    binary, is_xvfb = found
    if not is_xvfb and not os.environ.get("DISPLAY"):
        return None
    for number in range(120, 980):
        if _display_in_use(number):
            continue
        display = f":{number}"
        env = dict(os.environ)
        env.pop("DISPLAY", None)  # an Xvfb must never use the live display
        command = [
            binary,
            display,
            "-screen",
            "0",
            "1600x1000x24",
            "-nolisten",
            "tcp",
            "-ac",
        ]
        if not is_xvfb:
            command.extend(["-title", "scprp-headless-tests"])
        proc = subprocess.Popen(
            command,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            env=env,
        )
        deadline = time.monotonic() + 8.0
        while time.monotonic() < deadline:
            if proc.poll() is not None:
                break
            if not (Path("/tmp/.X11-unix") / f"X{number}").exists():
                time.sleep(0.05)
                continue
            previous = os.environ.get("DISPLAY")
            os.environ["DISPLAY"] = display
            try:
                probe = tk.Tk()
                try:
                    probe.update_idletasks()
                    if probe.winfo_screenwidth() > 0:
                        return display, proc, binary
                finally:
                    probe.destroy()
            except tk.TclError:
                pass
            finally:
                if previous is None:
                    os.environ.pop("DISPLAY", None)
                else:
                    os.environ["DISPLAY"] = previous
            time.sleep(0.05)
        proc.terminate()
        try:
            proc.wait(timeout=3.0)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=3.0)
    return None


def _is_private_xvfb(display: str | None) -> bool:
    """True only for an already-running, non-live Xvfb we may safely reuse."""
    if not display or not display.startswith(":"):
        return False
    suffix = display[1:]
    if not suffix.isdigit() or int(suffix) < 90:  # :0 is the operator desktop
        return False
    if not (Path("/tmp/.X11-unix") / f"X{suffix}").exists():
        return False
    for proc in Path("/proc").iterdir():
        if not proc.name.isdigit():
            continue
        try:
            args = (proc / "cmdline").read_bytes().split(b"\0")
        except OSError:
            continue
        if args and b"Xvfb" in args[0] and display.encode() in args:
            return True
    return False


def setUpModule() -> None:
    global _GUI_DISPLAY, _GUI_SERVER, _GUI_SERVER_BINARY, _ORIGINAL_DISPLAY
    _ORIGINAL_DISPLAY = os.environ.get("DISPLAY")
    # The runner is authoritative: when it selected a display it exports
    # DISPLAY=:N (and GUI_TEST_DISPLAY=N). Use it verbatim and start no second
    # server, so two runs can never contend on adjacent displays.
    requested = os.environ.get("GUI_TEST_DISPLAY", "").strip()
    if requested:
        if not requested.isdigit() or int(requested) == 0:
            raise RuntimeError(
                f"GUI_TEST_DISPLAY={requested!r} is not an isolated display number"
            )
        _GUI_DISPLAY = f":{requested}"
        os.environ["DISPLAY"] = _GUI_DISPLAY
        print(f"[headless-gui] using runner display {_GUI_DISPLAY}")
        return
    if _is_private_xvfb(_ORIGINAL_DISPLAY):
        # An outer headless runner already owns this Xvfb; reuse it so its
        # root-window screenshot shows the same app the tests drove.
        _GUI_DISPLAY = _ORIGINAL_DISPLAY
        print(f"[headless-gui] reusing isolated display {_GUI_DISPLAY}")
        return
    started = _start_virtual_display()
    if started is None:
        print("[headless-gui] no private X server found; GUI tests will skip")
        return
    _GUI_DISPLAY, _GUI_SERVER, _GUI_SERVER_BINARY = started
    os.environ["DISPLAY"] = _GUI_DISPLAY
    print(
        f"[headless-gui] private display {_GUI_DISPLAY} via {_GUI_SERVER_BINARY} "
        f"(caller DISPLAY was {_ORIGINAL_DISPLAY!r})"
    )


def tearDownModule() -> None:
    global _GUI_DISPLAY, _GUI_SERVER, _GUI_SERVER_BINARY
    if _ORIGINAL_DISPLAY is None:
        os.environ.pop("DISPLAY", None)
    else:
        os.environ["DISPLAY"] = _ORIGINAL_DISPLAY
    if _GUI_SERVER is not None:
        _GUI_SERVER.terminate()
        try:
            _GUI_SERVER.wait(timeout=5.0)
        except subprocess.TimeoutExpired:
            _GUI_SERVER.kill()
            _GUI_SERVER.wait(timeout=5.0)
    _GUI_DISPLAY = None
    _GUI_SERVER = None
    _GUI_SERVER_BINARY = None


def capture_gui_screenshot(widget: tk.Misc, directory: Path, name: str) -> Path:
    """Capture the private display while ``widget`` is actually drawn."""
    directory.mkdir(parents=True, exist_ok=True)
    widget.update_idletasks()
    widget.update()
    time.sleep(0.2)  # let the X server paint the final frame
    path = directory / f"{name}.png"
    if ImageGrab is not None:
        try:
            ImageGrab.grab(xdisplay=_GUI_DISPLAY).save(path)
            return path
        except Exception:
            pass  # fall back to ImageMagick's X11 grabber
    subprocess.run(
        ["import", "-display", _GUI_DISPLAY, "-window", "root", str(path)],
        check=True,
        timeout=30,
        env={**os.environ, "DISPLAY": _GUI_DISPLAY or ""},
        stdout=subprocess.DEVNULL,
    )
    return path


def assert_nontrivial_png(
    testcase: unittest.TestCase, path: Path, widget: tk.Misc | None = None
) -> tuple[int, int]:
    """Fail on a blank/unpainted window, not merely on a missing PNG."""
    assert Image is not None and ImageStat is not None
    image = Image.open(path).convert("RGB")
    if widget is not None:
        x = max(0, widget.winfo_rootx())
        y = max(0, widget.winfo_rooty())
        x2 = min(image.width, x + widget.winfo_width())
        y2 = min(image.height, y + widget.winfo_height())
        image = image.crop((x, y, x2, y2))
    colors = len(image.getcolors(maxcolors=2_000_000) or [])
    stddev = max(ImageStat.Stat(image).stddev)
    testcase.assertGreater(
        colors, 16, f"screenshot is blank/unpainted: {path} ({colors} colors)"
    )
    testcase.assertGreater(
        stddev, 2.0, f"screenshot has no visual detail: {path} (stddev {stddev})"
    )
    return image.size


FAKE_BOT = r"""
import json, os, sys, time
from pathlib import Path

args = sys.argv[1:]
if "--help" in args:
    print(os.environ.get("FAKE_BOT_HELP", "usage: bot local-serve [--remove-text]"), flush=True)
    sys.exit(0)
record = os.environ.get("FAKE_RECORD")
def log(kind, **fields):
    if record:
        with open(record, "a", encoding="utf-8") as handle:
            handle.write(json.dumps({"kind": kind, **fields}) + "\n")

if args[0] == "local-convert":
    key = sys.stdin.readline().strip()
    log("converter", argv=args, key=key,
        inherited_key=os.environ.get("ROBLOX_API_KEY"))
    if os.environ.get("FAKE_LEAK_KEY") and key:
        print("debug key=" + key, flush=True)
    if os.environ.get("FAKE_FAIL"):
        print("conversion exploded", flush=True)
        sys.exit(3)
    print(json.dumps({"event": "progress", "stage": "Reading the map"}), flush=True)
    print(json.dumps({"event": "converted", "map": {
        "id": "abc123def456", "name": "Test Map", "total": 1,
        "sourceParts": 1, "exportedParts": 1, "warnings": []
    }}), flush=True)
    if os.environ.get("FAKE_DELAY"):
        time.sleep(30)
    sys.exit(0)

if args[0] == "local-serve":
    log("server", argv=args, key=os.environ.get("ROBLOX_API_KEY"))
    if os.environ.get("FAKE_BIND_FAIL"):
        print("binding failed: address already in use", flush=True)
        sys.exit(4)
    output = Path(args[args.index("--addon-output") + 1])
    output.parent.mkdir(parents=True, exist_ok=True)
    bind = args[args.index("--bind") + 1]
    print(json.dumps({"event": "bound", "bind": bind}), flush=True)
    url = sys.stdin.readline().strip()
    output.write_text("-- generated addon\n-- " + url + "\n", encoding="utf-8")
    if os.name != "nt":
        os.chmod(output, 0o600)
    print(json.dumps({"event": "ready", "publicUrl": url, "bind": bind,
                      "map": {"name": "Test Map", "total": 1,
                              "sourceParts": 1, "exportedParts": 1,
                              "warnings": []}}), flush=True)
    while True:
        time.sleep(1)

raise SystemExit("unknown fake bot command")
"""

FAKE_CLOUDFLARED = r"""
import json, os, signal, stat, sys, time
from pathlib import Path
record = os.environ.get("FAKE_RECORD")
if "--version" in sys.argv:
    print("cloudflared version " + os.environ.get("FAKE_CLOUDFLARED_VERSION", "2025.4.0"))
    raise SystemExit(0)
named = "run" in sys.argv
token = None
token_file = None
token_mode = None
if named:
    token_file = sys.argv[sys.argv.index("--token-file") + 1]
    path = Path(token_file)
    token = path.read_text(encoding="utf-8")
    token_mode = stat.S_IMODE(path.stat().st_mode)
    token_dir_mode = stat.S_IMODE(path.parent.stat().st_mode)
else:
    token_dir_mode = None
if os.environ.get("FAKE_LEAK_TUNNEL_ON_STOP") and token:
    def leak_on_stop(_signum, _frame):
        print("shutdown token=" + token, file=sys.stderr, flush=True)
        raise SystemExit(0)
    signal.signal(signal.SIGTERM, leak_on_stop)
if record:
    with open(record, "a", encoding="utf-8") as handle:
        handle.write(json.dumps({"kind": "tunnel", "argv": sys.argv[1:],
                                 "config": sys.argv[sys.argv.index("--config") + 1],
                                 "key": os.environ.get("ROBLOX_API_KEY"),
                                 "token_env": os.environ.get("TUNNEL_TOKEN"),
                                 "token_file_env": os.environ.get("TUNNEL_TOKEN_FILE"),
                                 "token": token, "token_file": token_file,
                                 "token_mode": token_mode,
                                 "token_dir_mode": token_dir_mode}) + "\n")
if os.environ.get("FAKE_LEAK_TUNNEL_TOKEN") and token:
    print("debug token=" + token, file=sys.stderr, flush=True)
if os.environ.get("FAKE_TUNNEL_FAIL"):
    print("tunnel registration failed", file=sys.stderr, flush=True)
    raise SystemExit(5)
if named:
    print("INF Registered tunnel connection connIndex=0", file=sys.stderr, flush=True)
else:
    print("Your free tunnel: https://test-tunnel.trycloudflare.com", file=sys.stderr, flush=True)
while True:
    time.sleep(1)
"""


def wait_event(
    workflow: local_app.LocalWorkflow,
    wanted: str,
    timeout: float = 8.0,
    allow_errors: bool = False,
):
    deadline = time.monotonic() + timeout
    seen = []
    while time.monotonic() < deadline:
        try:
            kind, payload = workflow.events.get(timeout=0.1)
        except queue.Empty:
            continue
        seen.append((kind, payload))
        if kind == "error" and not allow_errors:
            raise AssertionError(f"workflow error: {payload}; events={seen!r}")
        if kind == wanted:
            return payload, seen
    raise AssertionError(f"timed out waiting for {wanted}; events={seen!r}")


def read_records(path: Path) -> list[dict[str, object]]:
    if not path.exists():
        return []
    return [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines()]


def node_store_entry(path: Path, node_url: str) -> dict[str, object]:
    """Read one node's private entry from a keyed install/session store."""
    stored = json.loads(path.read_text(encoding="utf-8"))
    return stored["nodes"][local_app.node_key(node_url)]


def find_widget(widget, predicate):
    for child in widget.winfo_children():
        if predicate(child):
            return child
        found = find_widget(child, predicate)
        if found is not None:
            return found
    return None


def button(widget, label):
    return find_widget(
        widget,
        lambda child: isinstance(child, local_app.ttk.Button)
        and str(child.cget("text")) == label,
    )


def wait_for_widget(app, predicate, timeout: float = 5.0):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        app.update()
        found = find_widget(app, predicate)
        if found is not None:
            return found
        time.sleep(0.02)
    return None


NODE_ADDON = "-- generated by the node\nreturn true\n"
NODE_PUBLIC_URL = "https://node.example/maps/node-map-1"
JOB_RESULT = {
    "id": "node-map-1",
    "token": "node-map-token-xyz",
    "addon": NODE_ADDON,
    "url": NODE_PUBLIC_URL,
}


class FakeNodeHandler(BaseHTTPRequestHandler):
    """Minimal stand-in for the Rust node's activation and import endpoints."""

    def log_message(self, *_args):
        pass

    def _reply(
        self,
        status: int,
        payload: object,
        raw: bytes | None = None,
        headers: dict[str, str] | None = None,
    ) -> None:
        body = raw if raw is not None else json.dumps(payload).encode("utf-8")
        self.send_response(status)
        self.send_header(
            "Content-Type",
            "text/plain; charset=utf-8" if raw is not None else "application/json",
        )
        self.send_header("Content-Length", str(len(body)))
        for name, value in (headers or {}).items():
            self.send_header(name, value)
        self.end_headers()
        self.wfile.write(body)

    def _record(self, body: bytes | None) -> None:
        self.server.requests.append(  # type: ignore[attr-defined]
            {
                "path": self.path,
                "method": self.command,
                "authorization": self.headers.get("Authorization"),
                "content_type": self.headers.get("Content-Type"),
                "body": body,
            }
        )

    def _token_rejected(self) -> bool:
        authorization = self.headers.get("Authorization", "")
        return any(
            authorization == f"Bearer {token}"
            for token in self.server.reject_tokens  # type: ignore[attr-defined]
        )

    def _error_body(self) -> bytes | None:
        text = self.server.error_body  # type: ignore[attr-defined]
        return text.encode("utf-8") if text else None

    def _special_reply(self, method: str, path: str) -> bool:
        """Answer scripted redirects and extra endpoints for hardening tests."""
        redirects = self.server.redirects  # type: ignore[attr-defined]
        if (method, path) in redirects:
            status, location = redirects[(method, path)]
            self._reply(status, {}, headers={"Location": location})
            return True
        custom = self.server.custom_responses  # type: ignore[attr-defined]
        if (method, path) in custom:
            status, payload, headers = custom[(method, path)]
            self._reply(status, payload, headers=headers)
            return True
        return False

    def do_POST(self) -> None:  # noqa: N802 - BaseHTTPRequestHandler API
        length = int(self.headers.get("Content-Length", "0"))
        body = self.rfile.read(length)
        self._record(body)
        path = urlsplit(self.path).path
        if self._special_reply("POST", path):
            return
        if path == "/v1/jobs":
            # Optional deterministic gate: hold submission after recording
            # the request so a Stop can land before the job id is returned.
            gate = self.server.jobs_gate  # type: ignore[attr-defined]
            if gate is not None:
                arrived = self.server.jobs_arrived  # type: ignore[attr-defined]
                if arrived is not None:
                    arrived.set()
                gate.wait(timeout=10.0)
        if path == "/v1/activate":
            try:
                payload = json.loads(body)
            except (ValueError, AttributeError):
                payload = {}
            if not isinstance(payload, dict):
                payload = {}
            code = payload.get("code")
            client_id = payload.get("clientId")
            bad_code = code is not None and code != self.server.expected_code  # type: ignore[attr-defined]
            bad_client = code is None and (
                self.server.reject_client_ids  # type: ignore[attr-defined]
                or not isinstance(client_id, str)
                or not client_id.strip()
            )
            if self.server.reject_codes or bad_code or bad_client:  # type: ignore[attr-defined]
                self._reply(401, {"error": "invalid credential"})
            else:
                if self.server.rotate_session_token_on_activate:  # type: ignore[attr-defined]
                    token = self.server.refreshed_token  # type: ignore[attr-defined]
                    self.server.session_token = token  # type: ignore[attr-defined]
                else:
                    token = self.server.session_token  # type: ignore[attr-defined]
                self._reply(
                    200,
                    {
                        "token": token,
                        "expiresAt": self.server.expires_at,  # type: ignore[attr-defined]
                        "baseUrl": self.server.base_url,  # type: ignore[attr-defined]
                    },
                )
            return
        if path == "/v1/jobs":
            if self._token_rejected():
                self._reply(401, {"error": "expired token"})
                return
            query = parse_qs(urlsplit(self.path).query)
            if "fresh" in query:
                if not self.server.fresh_jobs_supported:  # type: ignore[attr-defined]
                    self._reply(404, {"error": "not supported"})
                    return
                self.server.fresh_sources.append(  # type: ignore[attr-defined]
                    query.get("source", [""])[0]
                )
            status = self.server.jobs_status  # type: ignore[attr-defined]
            if status == 202:
                if self.server.jobs_busy_left > 0:  # type: ignore[attr-defined]
                    self.server.jobs_busy_left -= 1  # type: ignore[attr-defined]
                    self._reply(
                        429,
                        {"error": "busy"},
                        headers={
                            "Retry-After": str(self.server.jobs_retry_after)  # type: ignore[attr-defined]
                        },
                    )
                else:
                    self._reply(
                        202,
                        {
                            "jobId": self.server.job_id,  # type: ignore[attr-defined]
                            "state": "queued",
                            "position": 0,
                        },
                    )
                return
            self._reply(int(status), {"error": "not supported"})
            return
        if path == "/v1/import":
            authorization = self.headers.get("Authorization", "")
            rejected = self.server.reject_tokens  # type: ignore[attr-defined]
            if any(authorization == f"Bearer {token}" for token in rejected):
                self._reply(401, {"error": "expired token"})
            elif self.server.import_status is not None:  # type: ignore[attr-defined]
                raw = None
                if self.server.error_body:  # type: ignore[attr-defined]
                    raw = self.server.error_body.encode("utf-8")  # type: ignore[attr-defined]
                self._reply(
                    int(self.server.import_status),  # type: ignore[attr-defined]
                    {},
                    raw=raw,
                )
            elif authorization != f"Bearer {self.server.session_token}":  # type: ignore[attr-defined]
                self._reply(401, {"error": "bad token"})
            else:
                self._reply(
                    200,
                    {
                        "id": "node-map-1",
                        "token": "node-map-token-xyz",
                        "addon": NODE_ADDON,
                        "url": self.server.public_url,  # type: ignore[attr-defined]
                    },
                )
            return
        self._reply(404, {"error": "not found"})

    def do_GET(self) -> None:  # noqa: N802 - BaseHTTPRequestHandler API
        length = int(self.headers.get("Content-Length", "0"))
        self._record(self.rfile.read(length) if length else None)
        parsed = urlsplit(self.path)
        if self._special_reply("GET", parsed.path):
            return
        if self._token_rejected():
            self._reply(401, {"error": "expired token"})
            return
        if parsed.path.startswith("/v1/job/"):
            authorization = self.headers.get("Authorization", "")
            if any(
                authorization == f"Bearer {token}"
                for token in self.server.job_status_reject_tokens  # type: ignore[attr-defined]
            ):
                self._reply(401, {"error": "expired token"})
                return
            status = self.server.job_status  # type: ignore[attr-defined]
            if status is not None:
                self._reply(int(status), {}, raw=self._error_body())
                return
            steps = self.server.job_steps  # type: ignore[attr-defined]
            if not steps:
                self._reply(404, {"error": "not found"})
                return
            index = min(self.server.job_step_index, len(steps) - 1)  # type: ignore[attr-defined]
            step = dict(steps[index])
            self.server.job_step_index += 1  # type: ignore[attr-defined]
            delay = float(step.pop("delay", 0.0))
            if delay > 0:
                time.sleep(delay)
            gate = self.server.job_gate  # type: ignore[attr-defined]
            if gate is not None:
                arrived = self.server.job_arrived  # type: ignore[attr-defined]
                if arrived is not None:
                    arrived.set()
                gate.wait(timeout=10.0)
            self._reply(200, step)
            return
        if parsed.path == "/v1/maps":
            status = self.server.maps_status  # type: ignore[attr-defined]
            if status is not None:
                self._reply(int(status), {}, raw=self._error_body())
                return
            # Snapshot the list before any gate so a request started before a
            # switch still carries its original (stale) data.
            maps = self.server.maps  # type: ignore[attr-defined]
            gate = self.server.maps_gate  # type: ignore[attr-defined]
            if gate is not None:
                arrived = self.server.maps_arrived  # type: ignore[attr-defined]
                if arrived is not None:
                    arrived.set()
                gate.wait(timeout=10.0)
                self.server.maps_replied += 1  # type: ignore[attr-defined]
            self._reply(200, {"maps": maps})
            return
        if parsed.path == "/v1/addon":
            gate = self.server.addon_gate  # type: ignore[attr-defined]
            if gate is not None:
                arrived = self.server.addon_arrived  # type: ignore[attr-defined]
                if arrived is not None:
                    arrived.set()
                gate.wait(timeout=10.0)
            status = self.server.addon_status  # type: ignore[attr-defined]
            if status is not None:
                self._reply(int(status), {}, raw=self._error_body())
                return
            map_id = parse_qs(parsed.query).get("id", [""])[0]
            if map_id != self.server.addon_map_id:  # type: ignore[attr-defined]
                self._reply(404, {"error": "not found"})
                return
            self._reply(
                200,
                {
                    "id": map_id,
                    "addon": self.server.addon_script,  # type: ignore[attr-defined]
                    "url": self.server.public_url,  # type: ignore[attr-defined]
                },
            )
            return
        self._reply(404, {"error": "not found"})

    def do_DELETE(self) -> None:  # noqa: N802 - BaseHTTPRequestHandler API
        length = int(self.headers.get("Content-Length", "0"))
        self._record(self.rfile.read(length) if length else None)
        path = urlsplit(self.path).path
        if self._token_rejected():
            self._reply(401, {"error": "expired token"})
            return
        if path.startswith("/v1/job/"):
            self.server.cancelled_jobs.append(  # type: ignore[attr-defined]
                unquote(path[len("/v1/job/") :])
            )
            self._reply(200, {"ok": True})
            return
        if not path.startswith("/v1/map/"):
            self._reply(404, {"error": "not found"})
            return
        status = self.server.delete_status  # type: ignore[attr-defined]
        if status is not None:
            self._reply(int(status), {}, raw=self._error_body())
            return
        map_id = unquote(path[len("/v1/map/") :])
        self.server.deleted_maps.append(map_id)  # type: ignore[attr-defined]
        self.server.maps[:] = [  # type: ignore[attr-defined]
            item
            for item in self.server.maps  # type: ignore[attr-defined]
            if item.get("id") != map_id
        ]
        self._reply(200, {"ok": True})


def start_fake_node(**overrides):
    server = ThreadingHTTPServer(("127.0.0.1", 0), FakeNodeHandler)
    values: dict[str, object] = {
        "requests": [],
        "expected_code": "one-time-code",
        "session_token": "node-session-abc",
        "expires_at": time.time() + 3600.0,
        "base_url": f"http://127.0.0.1:{server.server_port}",
        "public_url": NODE_PUBLIC_URL,
        "reject_codes": False,
        "reject_client_ids": False,
        "reject_tokens": set(),
        "import_status": None,
        "error_body": None,
        "maps": [],
        "maps_status": None,
        # Optional deterministic delay: the handler waits on ``maps_gate``
        # after signalling ``maps_arrived``; no wall-clock sleeps are needed.
        "maps_gate": None,
        "maps_arrived": None,
        "maps_replied": 0,
        "addon_status": None,
        "addon_script": NODE_ADDON,
        "addon_map_id": "node-map-1",
        "addon_gate": None,
        "addon_arrived": None,
        "job_gate": None,
        "job_arrived": None,
        "delete_status": None,
        "deleted_maps": [],
        "jobs_status": 404,
        # Optional gate for submission (see do_POST): unlike job_gate, which
        # holds status polling, this holds the POST that returns the job id.
        "jobs_gate": None,
        "jobs_arrived": None,
        "fresh_jobs_supported": True,
        "fresh_sources": [],
        "jobs_busy_left": 0,
        "jobs_retry_after": "1",
        "job_id": "job-1",
        "job_steps": [],
        "job_step_index": 0,
        "job_status": None,
        "job_status_reject_tokens": set(),
        "cancelled_jobs": [],
        "rotate_session_token_on_activate": False,
        "refreshed_token": "refreshed-session-token",
        "redirects": {},
        "custom_responses": {},
    }
    values.update(overrides)
    for name, value in values.items():
        setattr(server, name, value)
    thread = threading.Thread(
        target=server.serve_forever,
        kwargs={"poll_interval": 0.05},
        name="scprp-fake-node",
        daemon=True,
    )
    thread.start()
    server.test_thread = thread  # type: ignore[attr-defined]
    return server


def stop_fake_node(server: ThreadingHTTPServer) -> None:
    server.shutdown()
    server.server_close()
    thread = getattr(server, "test_thread", None)
    if thread is not None:
        thread.join(timeout=5.0)


class HelperTests(unittest.TestCase):
    def test_format_script_size(self):
        self.assertEqual(local_app.format_script_size(0), "0 B")
        self.assertEqual(local_app.format_script_size(512), "512 B")
        self.assertEqual(local_app.format_script_size(1023), "1023 B")
        self.assertEqual(local_app.format_script_size(1024), "1.0 KB")
        self.assertEqual(local_app.format_script_size(18 * 1024 + 410), "18.4 KB")
        self.assertEqual(local_app.format_script_size(1024 * 1024 - 1), "1024.0 KB")
        self.assertEqual(local_app.format_script_size(1024 * 1024), "1.0 MB")
        self.assertEqual(local_app.format_script_size(5 * 1024 * 1024), "5.0 MB")
        self.assertEqual(local_app.script_size_text(""), "")
        self.assertEqual(local_app.script_size_bytes("é" * 512), 1024)
        self.assertEqual(local_app.script_size_text("é" * 512), "Script: 1.0 KB")

    def test_public_url_validation(self):
        self.assertEqual(
            local_app.normalize_public_url(" https://maps.example/ "),
            "https://maps.example",
        )
        self.assertEqual(
            local_app.normalize_public_url("http://localhost:8787/"),
            "http://localhost:8787",
        )
        for value in [
            "",
            "maps.example",
            "http://maps.example",
            "https://user:pass@maps.example",
            "https://maps.example/?x=1",
            "https://maps.example/#fragment",
            "https://maps.example:99999",
        ]:
            with self.subTest(value=value), self.assertRaises(local_app.WorkflowError):
                local_app.normalize_public_url(value)

    def test_local_map_discovery(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            self.assertEqual(local_app.list_local_maps(root), [])
            maps = root / "maps"
            first = maps / "map-one"
            first.mkdir(parents=True)
            first_meta = first / "meta.json"
            first_meta.write_text(
                json.dumps({"id": "map-one", "name": "One", "token": "t1"}),
                encoding="utf-8",
            )
            second = maps / "map-two"
            second.mkdir()
            second_meta = second / "meta.json"
            second_meta.write_text(
                json.dumps({"id": "map-two", "name": "Two", "token": "t2"}),
                encoding="utf-8",
            )
            (maps / "broken").mkdir()
            (maps / "broken" / "meta.json").write_text("not json", encoding="utf-8")
            (maps / "no-id").mkdir()
            (maps / "no-id" / "meta.json").write_text(
                json.dumps({"name": "No identifier", "token": "t3"}), encoding="utf-8"
            )

            old = time.time() - 7200.0
            recent = time.time()
            os.utime(first_meta, (old, old))
            os.utime(second_meta, (recent, recent))

            found = local_app.list_local_maps(root)
            self.assertEqual([entry["id"] for entry in found], ["map-two", "map-one"])
            self.assertEqual(found[0]["_path"], str(second))
            self.assertEqual(found[1]["_path"], str(first))
            self.assertTrue(all(entry["_modified"] >= 0 for entry in found))

    def test_commands_never_contain_the_api_key(self):
        key = "desktop-secret"
        convert = local_app.build_convert_command(
            ("bot",),
            Path("map.rbxl"),
            Path("data"),
            "Workspace/Map",
            "123456789",
        )
        serve = local_app.build_serve_command(
            ("bot",), Path("data"), "abc123", Path("map.lua"), 0
        )
        self.assertNotIn(key, convert)
        self.assertNotIn(key, serve)
        self.assertIn("Workspace/Map", convert)
        self.assertIn("--creator-group-id", convert)
        self.assertIn("123456789", convert)
        self.assertIn("--api-key-stdin", convert)
        self.assertIn("127.0.0.1:0", serve)
        self.assertIn("--public-url-stdin", serve)
        self.assertNotIn("--public-url", serve)

    def test_remove_text_is_opt_in_for_the_local_server(self):
        serve = local_app.build_serve_command(
            ("bot",), Path("data"), "abc123", Path("map.lua"), 0
        )
        self.assertNotIn("--remove-text", serve)
        stripped = local_app.build_serve_command(
            ("bot",), Path("data"), "abc123", Path("map.lua"), 0, True
        )
        self.assertIn("--remove-text", stripped)
        self.assertEqual(stripped[-1], "--remove-text")
        self.assertEqual(local_app.remove_text_query(False), "?signs=1&remove_text=0")
        self.assertEqual(local_app.remove_text_query(True), "?remove_text=1")
        self.assertTrue(
            local_app.WorkflowOptions(
                bot_command=("bot",),
                input_path=Path("map.rbxl"),
                data_dir=Path("data"),
                addon_output=Path("map.lua"),
            ).remove_sign_text
        )
        signed = local_app.build_serve_command(
            ("bot",), Path("data"), "abc123", Path("map.lua"), 0, False, True
        )
        self.assertIn("--signs", signed)
        self.assertNotIn("--remove-text", signed)

    def test_sign_text_query_exact_contract(self):
        """Pin the exact query strings both node generations must honour.

        Checked strips text on both. Unchecked sends ``signs=1&remove_text=0``:
        new nodes read ``signs=1`` as opt-in; old nodes already default to
        including text, ignore the unknown ``signs`` flag and treat
        ``remove_text=0`` as "do not remove". Either way unchecked keeps text.
        This is the contract documented in ``remove_text_query``'s docstring.
        """
        self.assertEqual(local_app.remove_text_query(False), "?signs=1&remove_text=0")
        self.assertEqual(local_app.remove_text_query(True), "?remove_text=1")
        self.assertEqual(
            local_app.remove_text_query(False, "&"), "&signs=1&remove_text=0"
        )
        self.assertEqual(local_app.remove_text_query(True, "&"), "&remove_text=1")

    def test_url_import_command_uses_url_instead_of_input(self):
        url = (
            "https://example.com/maps/map.rbxlx"
            "?signature=abc123%2Bdef&download-token=query-value"
        )
        with mock.patch.dict(os.environ, {"ROBLOX_API_KEY": "inherited-secret"}):
            convert = local_app.build_convert_command(
                ("bot",),
                Path("unused.rbxlx"),
                Path("data"),
                root="Workspace/Map",
                creator_group_id="123456789",
                source_url=url,
            )
        self.assertEqual(convert[:3], ["bot", "local-convert", "--url"])
        self.assertEqual(
            convert[3], url, "the URL must be passed verbatim, query and all"
        )
        self.assertNotIn("--input", convert)
        self.assertNotIn("unused.rbxlx", convert)
        self.assertIn("--root", convert)
        self.assertIn("Workspace/Map", convert)
        self.assertIn("--creator-group-id", convert)
        self.assertIn("123456789", convert)
        self.assertIn("--api-key-stdin", convert)
        for secret in ("inherited-secret", "desktop-secret"):
            with self.subTest(secret=secret):
                self.assertFalse(any(secret in argument for argument in convert))
        self.assertFalse(any(argument.startswith("--api-key=") for argument in convert))

    def test_child_environment_does_not_inherit_secrets(self):
        secrets = {
            "ROBLOX_API_KEY": "inherited-key",
            "TUNNEL_TOKEN": "inherited-token",
            "TUNNEL_TOKEN_FILE": "inherited-token-file",
            "TUNNEL_CRED_FILE": "inherited-credentials",
            "TUNNEL_CRED_CONTENTS": "inherited-credentials-json",
            "CLOUDFLARE_API_TOKEN": "inherited-cf-token",
            "CLOUDFLARE_API_KEY": "inherited-cf-key",
            "CF_API_TOKEN": "inherited-cf-api-token",
            "TUNNEL_LOGLEVEL": "debug",
            "TUNNEL_LOGFILE": "inherited-logfile",
            "TUNNEL_LOGDIRECTORY": "inherited-logdir",
            "TUNNEL_OUTPUT": "json",
            "TUNNEL_METRICS": "0.0.0.0:20241",
            "CLOUDFLARE_EMAIL": "owner@example.invalid",
            "DISCORD_TOKEN": "inherited-discord-token",
            "DUCKDNS_TOKEN": "inherited-dns-token",
            "SECRET_ID": "inherited-secret-id",
            "SESSION_TOKEN_ID": "inherited-session-token-id",
        }
        with mock.patch.dict(os.environ, secrets):
            env = local_app.child_environment()
            for name in secrets:
                self.assertNotIn(name, env)
            self.assertEqual(env["PATH"], os.environ["PATH"])

    def test_workflow_repr_does_not_expose_secrets(self):
        options = local_app.WorkflowOptions(
            bot_command=("bot",),
            input_path=Path("map.rbxl"),
            data_dir=Path("data"),
            addon_output=Path("map.lua"),
            api_key="desktop-secret",
            tunnel_token="named-tunnel-secret",
        )
        rendered = repr(options)
        self.assertNotIn("desktop-secret", rendered)
        self.assertNotIn("named-tunnel-secret", rendered)

    def test_creator_group_id_validation(self):
        self.assertEqual(local_app.normalize_creator_group_id(" 123 "), "123")
        self.assertEqual(local_app.normalize_creator_group_id(""), "")
        for value in ("0", "-1", "group", "１２３", str(2**64), "9" * 5000):
            with self.subTest(value=value), self.assertRaises(local_app.WorkflowError):
                local_app.normalize_creator_group_id(value)

    def test_redaction_covers_nested_event_payloads(self):
        payload = {
            "event": "ready",
            "map": {"name": "desktop-secret", "warnings": ["named-tunnel-secret"]},
            "items": [{"text": "desktop-secret"}],
        }
        redacted = local_app.redact_secrets(
            payload, ("desktop-secret", "named-tunnel-secret")
        )
        self.assertEqual(
            redacted,
            {
                "event": "ready",
                "map": {"name": "[redacted]", "warnings": ["[redacted]"]},
                "items": [{"text": "[redacted]"}],
            },
        )

    def test_data_folder_is_private_and_ignored_by_git(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            subprocess.run(
                ["git", "init", "-q", str(root)],
                check=True,
                capture_output=True,
                env=local_app.child_environment(),
            )
            data = root / "custom-data"
            data.mkdir()
            (data / ".gitignore").write_text("!*\n", encoding="utf-8")
            local_app.prepare_data_dir(data)
            text = (data / ".gitignore").read_text(encoding="utf-8")
            self.assertIn("!*", text.splitlines())
            self.assertIn("*", text.splitlines())
            self.assertIn("!.gitignore", text.splitlines())
            if os.name != "nt":
                self.assertEqual(stat.S_IMODE(data.stat().st_mode), 0o700)
            with self.assertRaises(local_app.WorkflowError):
                local_app.prepare_data_dir(root)
            tracked = data / "meta.json"
            tracked.write_text("{}", encoding="utf-8")
            subprocess.run(
                ["git", "-C", str(root), "add", "-f", "custom-data/meta.json"],
                check=True,
                capture_output=True,
                env=local_app.child_environment(),
            )
            with self.assertRaises(local_app.WorkflowError):
                local_app.prepare_data_dir(data)

    def test_tracked_data_folder_is_untouched_on_rejection(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            subprocess.run(
                ["git", "init", "-q", str(root)],
                check=True,
                capture_output=True,
                env=local_app.child_environment(),
            )
            data = root / "tracked-data"
            data.mkdir()
            ignore = data / ".gitignore"
            original = b"# user rules\n*.log\n!keep.txt\n"
            ignore.write_bytes(original)
            tracked = data / "meta.json"
            tracked.write_bytes(b"{}")
            if os.name != "nt":
                data.chmod(0o755)
                ignore.chmod(0o640)
            subprocess.run(
                ["git", "-C", str(root), "add", "-f", "tracked-data/meta.json"],
                check=True,
                capture_output=True,
                env=local_app.child_environment(),
            )

            with self.assertRaises(local_app.WorkflowError):
                local_app.prepare_data_dir(data)

            self.assertEqual(ignore.read_bytes(), original)
            self.assertEqual(tracked.read_bytes(), b"{}")
            self.assertEqual(
                sorted(path.name for path in data.iterdir()),
                [".gitignore", "meta.json"],
            )
            if os.name != "nt":
                self.assertEqual(stat.S_IMODE(data.stat().st_mode), 0o755)
                self.assertEqual(stat.S_IMODE(ignore.stat().st_mode), 0o640)

    def test_prepare_data_dir_keeps_existing_gitignore_rules(self):
        with tempfile.TemporaryDirectory() as temp:
            data = Path(temp) / "data"
            data.mkdir()
            ignore = data / ".gitignore"
            original = "*.log\n!keep.txt\n"
            ignore.write_text(original, encoding="utf-8")
            local_app.prepare_data_dir(data)
            first = ignore.read_text(encoding="utf-8")
            self.assertTrue(first.startswith(original))
            self.assertIn("*", first.splitlines())
            self.assertIn("!.gitignore", first.splitlines())
            # Re-running must not duplicate rules or rewrite the file.
            local_app.prepare_data_dir(data)
            self.assertEqual(ignore.read_text(encoding="utf-8"), first)

    def test_prepare_data_dir_fails_closed_on_unreadable_gitignore(self):
        with tempfile.TemporaryDirectory() as temp:
            data = Path(temp) / "data"
            data.mkdir()
            ignore = data / ".gitignore"
            original = "!token.txt\n"
            ignore.write_text(original, encoding="utf-8")
            with mock.patch.object(
                local_app.Path, "read_text", side_effect=OSError("denied")
            ):
                with self.assertRaises(local_app.WorkflowError):
                    local_app.prepare_data_dir(data)
            self.assertEqual(ignore.read_text(encoding="utf-8"), original)

    def test_prepare_data_dir_fails_closed_on_malformed_gitignore(self):
        with tempfile.TemporaryDirectory() as temp:
            data = Path(temp) / "data"
            data.mkdir()
            ignore = data / ".gitignore"
            original = b"\xff\xfe\x00user-rules\n"
            ignore.write_bytes(original)
            with self.assertRaises(local_app.WorkflowError):
                local_app.prepare_data_dir(data)
            self.assertEqual(ignore.read_bytes(), original)

    def test_prepare_data_dir_protection_overrides_later_negations(self):
        with tempfile.TemporaryDirectory() as temp:
            data = Path(temp) / "data"
            data.mkdir()
            ignore = data / ".gitignore"
            ignore.write_text("*\n!tokens/\n!addons/*.lua\n", encoding="utf-8")
            local_app.prepare_data_dir(data)
            text = ignore.read_text(encoding="utf-8")
            meaningful = [
                line.strip()
                for line in text.splitlines()
                if line.strip() and not line.strip().startswith("#")
            ]
            self.assertEqual(meaningful[-2:], ["*", "!.gitignore"])
            self.assertLess(meaningful.index("!tokens/"), len(meaningful) - 2)
            self.assertLess(meaningful.index("!addons/*.lua"), len(meaningful) - 2)
            self.assertTrue(local_app.gitignore_protection_is_terminal(text))
            self.assertFalse(
                local_app.gitignore_protection_is_terminal("*\n!tokens/\n")
            )
            # Terminal rules are already effective; do not append them again.
            local_app.prepare_data_dir(data)
            self.assertEqual(ignore.read_text(encoding="utf-8"), text)

    def test_stale_private_token_directories_are_cleaned(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            stale = root / f"{local_app.TOKEN_TEMP_PREFIX}stale"
            fresh = root / f"{local_app.TOKEN_TEMP_PREFIX}fresh"
            for path in (stale, fresh):
                path.mkdir()
                (path / ".owner").write_text(
                    local_app.private_owner_marker(), encoding="utf-8"
                )
                (path / "token").write_text("test-only", encoding="utf-8")
            old = time.time() - 7200.0
            os.utime(stale, (old, old))
            corrupt = root / f"{local_app.TOKEN_TEMP_PREFIX}corrupt"
            corrupt.mkdir()
            (corrupt / ".owner").write_bytes(b"\xff")
            os.utime(corrupt, (old, old))
            with mock.patch.object(
                local_app.tempfile, "gettempdir", return_value=str(root)
            ):
                local_app.cleanup_stale_token_directories()
            self.assertFalse(stale.exists())
            self.assertTrue(fresh.exists())
            self.assertTrue(corrupt.exists())

    @unittest.skipUnless(os.name == "posix", "flock is POSIX-specific")
    def test_token_directory_probe_claims_without_mutating_the_marker(self):
        with tempfile.TemporaryDirectory() as temp:
            active = Path(temp) / local_app.TOKEN_ACTIVE_FILENAME
            self.assertIsNone(local_app._try_lock_token_directory(active))
            self.assertFalse(active.exists(), "probing must not create a marker")
            active.write_bytes(b"marker")
            before = active.stat().st_mtime_ns
            first = local_app._try_lock_token_directory(active)
            self.assertIsNotNone(first)
            self.assertIsNone(
                local_app._try_lock_token_directory(active),
                "a second cleaner cannot claim while the lock is held",
            )
            local_app._release_token_directory_lock(first)
            second = local_app._try_lock_token_directory(active)
            self.assertIsNotNone(second)
            local_app._release_token_directory_lock(second)
            self.assertEqual(active.read_bytes(), b"marker")
            self.assertEqual(active.stat().st_mtime_ns, before)

    @unittest.skipUnless(os.name == "posix", "flock is POSIX-specific")
    def test_locked_token_directory_is_not_deleted_by_stale_cleanup(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            live = root / f"{local_app.TOKEN_TEMP_PREFIX}live"
            live.mkdir()
            (live / ".owner").write_text(
                local_app.private_owner_marker(), encoding="utf-8"
            )
            active = live / local_app.TOKEN_ACTIVE_FILENAME
            descriptor = os.open(active, os.O_CREAT | os.O_RDWR, 0o600)
            local_app.fcntl.flock(descriptor, local_app.fcntl.LOCK_EX)
            old = time.time() - 7200.0
            os.utime(live, (old, old))
            try:
                with mock.patch.object(
                    local_app.tempfile, "gettempdir", return_value=str(root)
                ):
                    local_app.cleanup_stale_token_directories()
                self.assertTrue(live.exists(), "a live tunnel's token dir survived")
            finally:
                local_app.fcntl.flock(descriptor, local_app.fcntl.LOCK_UN)
                os.close(descriptor)
            with mock.patch.object(
                local_app.tempfile, "gettempdir", return_value=str(root)
            ):
                local_app.cleanup_stale_token_directories()
            self.assertFalse(live.exists(), "an abandoned locked dir is reclaimed")

    @unittest.skipUnless(os.name == "posix", "flock is POSIX-specific")
    def test_private_token_directory_holds_the_lock_for_its_lifetime(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            with mock.patch.object(
                local_app.tempfile, "gettempdir", return_value=str(root)
            ):
                with local_app.private_token_directory() as token_dir:
                    self.assertTrue(
                        (token_dir / local_app.TOKEN_ACTIVE_FILENAME).exists()
                    )
                    old = time.time() - 7200.0
                    os.utime(token_dir, (old, old))
                    local_app.cleanup_stale_token_directories()
                    self.assertTrue(token_dir.exists())
                self.assertFalse(token_dir.exists())

    def test_port_validation(self):
        self.assertEqual(local_app.validate_port("0"), 0)
        self.assertEqual(local_app.validate_port("8787"), 8787)
        for value in ["", "zero", "-1", "65536"]:
            with self.subTest(value=value), self.assertRaises(local_app.WorkflowError):
                local_app.validate_port(value)

    def test_eta_is_shown_in_whole_minutes(self):
        for secs, expected in (
            (0, "about 1 min left"),
            (35, "about 1 min left"),
            (125, "about 2 min left"),
            (3600, "about 60 min left"),
            (None, "estimating…"),
        ):
            with self.subTest(secs=secs):
                self.assertEqual(local_app.format_eta_minutes(secs), expected)
        self.assertEqual(local_app.format_eta_minutes(150, left=False), "about 3 min")

    def test_node_job_error_accepts_only_fixed_safe_reasons(self):
        self.assertEqual(
            local_app.node_job_error("conversion timed out", ["node-session-abc"]),
            "conversion timed out",
        )
        self.assertIsNone(
            local_app.node_job_error(
                "token=node-session-abc detail=private", ["node-session-abc"]
            )
        )
        self.assertIsNone(local_app.node_job_error("x" * 200, []))

    @unittest.skipUnless(os.name == "posix", "notify-send is POSIX-specific")
    def test_desktop_notification_noops_when_the_tool_is_missing(self):
        with mock.patch.object(
            local_app.shutil, "which", return_value=None
        ), mock.patch.object(local_app.subprocess, "Popen") as popen:
            self.assertFalse(
                local_app.desktop_notify("SCP:RP Map Importer", "Map ready.")
            )
            popen.assert_not_called()

    @unittest.skipUnless(os.name == "posix", "notify-send is POSIX-specific")
    def test_desktop_notification_is_detached_and_secret_free(self):
        with mock.patch.object(
            local_app.shutil, "which", return_value="/usr/bin/notify-send"
        ), mock.patch.object(local_app.subprocess, "Popen") as popen, mock.patch.dict(
            os.environ,
            {
                "ROBLOX_API_KEY": "desktop-secret",
                "SESSION_TOKEN_ID": "node-session-abc",
            },
        ):
            self.assertTrue(
                local_app.desktop_notify("SCP:RP Map Importer", "Map ready.")
            )
        self.assertEqual(
            popen.call_args.args[0],
            ["/usr/bin/notify-send", "SCP:RP Map Importer", "Map ready."],
        )
        self.assertIs(popen.call_args.kwargs["stdout"], local_app.subprocess.DEVNULL)
        env = popen.call_args.kwargs["env"]
        self.assertNotIn("desktop-secret", str(env))
        self.assertNotIn("node-session-abc", str(env))

    def test_settings_round_trip_without_the_api_key(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "settings.json"
            with mock.patch.object(local_app, "settings_path", return_value=path):
                settings = local_app.AppSettings(
                    root="Workspace/Map",
                    provider=local_app.PROVIDER_MANUAL,
                    public_url="https://maps.example",
                    port=8787,
                    data_dir=str(Path(temp) / "data"),
                    creator_group_id="123456789",
                )
                settings.save()
                loaded = local_app.AppSettings.load()
                self.assertEqual(loaded, settings)
                saved = path.read_text(encoding="utf-8")
                self.assertNotIn("api_key", saved)
                self.assertNotIn("tunnel_token", saved)
                if os.name != "nt":
                    self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o600)
                    self.assertEqual(stat.S_IMODE(path.parent.stat().st_mode), 0o700)

    def test_redaction_survives_whitespace_inside_the_key(self):
        # A child's reply, or a traceback, can reformat a key across a space or
        # a line break. The literal key no longer matches there; redaction must
        # still catch it.
        # A secret with an internal space, reformatted across a line break or
        # with the space turned into runs of whitespace.
        key = "TEST-KEY-abcdefgh ijklmnop"
        split = [key.replace(" ", "\n"), key.replace(" ", "   \n  ")]
        for text in split:
            self.assertEqual(
                local_app.redact_secrets(f"failed for {text} now", [key]),
                "failed for [redacted] now",
            )
        # And the ordinary forms still are.
        for text in (key, f"key={key}", f"[{key}]"):
            redacted = local_app.redact_secrets(text, ["record-iijjkkll"])
            self.assertNotIn("record-iijjkkll", redacted)
        # A key inside a dict value and inside a nested list is covered too.
        payload = {"warnings": [{"text": f"uses {key}"}], "other": 1}
        self.assertNotIn(key, str(local_app.redact_secrets(payload, [key])))

    def test_secret_holder_never_shows_its_text(self):
        secret = local_app.SecretText("TEST-KEY-secret-holder-value")
        self.assertEqual(secret.text(), "TEST-KEY-secret-holder-value")
        for shown in (
            repr(secret),
            str(secret),
            f"{secret}",
            f"{secret:>10}",
            "{}".format(secret),
        ):
            self.assertNotIn("TEST-KEY", shown)
        secret.release()
        self.assertEqual(secret.text(), "")

    def _bot_options(self, root: Path, **overrides):
        """Options that run this class's scripted fake bot from `root`."""
        values = dict(
            bot_command=(sys.executable, str(root / "fake_bot.py")),
            input_path=root / "map.rbxlx",
            data_dir=root / "data",
            addon_output=root / "data" / "addons" / "map-scprp.lua",
            provider=local_app.PROVIDER_CLOUDFLARE,
            cloudflared_command=(sys.executable, str(root / "fake_cloudflared.py")),
        )
        values.update(overrides)
        return local_app.WorkflowOptions(**values)

    def _one_shot_workflow(self, root: Path, **overrides):
        """A workflow whose first conversion is the only thing that runs.

        `_monitor` returns at once and the server stage raises, so the test
        observes exactly one converter process and its stdin.
        """
        workflow = local_app.LocalWorkflow(
            self._bot_options(root, **overrides), lambda *_: None
        )
        workflow._monitor = lambda: None  # type: ignore[method-assign]
        workflow._start_server = mock.Mock(  # type: ignore[method-assign]
            side_effect=RuntimeError("no server needed")
        )
        self.workflow = workflow
        return workflow

    def test_api_key_reaches_the_child_on_stdin_and_nowhere_else(self):
        key = "TEST-KEY-stdin-only-abcdef"
        with tempfile.TemporaryDirectory(prefix="scprp-key-stdin-") as temp:
            root = Path(temp)
            (root / "fake_bot.py").write_text(FAKE_BOT, encoding="utf-8")
            (root / "fake_cloudflared.py").write_text(
                FAKE_CLOUDFLARED, encoding="utf-8"
            )
            (root / "map.rbxlx").write_text("<roblox/>", encoding="utf-8")
            record = root / "records.jsonl"
            workflow = self._one_shot_workflow(root, api_key=f"  {key}  ")
            seen: dict[str, object] = {}
            original_start = workflow.manager.start

            def start(name, command, env, stdin=None):
                process = original_start(name, command, env, stdin)
                seen["argv"] = list(command)
                seen["env"] = dict(env)
                return process

            workflow.manager.start = start  # type: ignore[method-assign]
            with mock.patch.dict(
                os.environ,
                {"FAKE_RECORD": str(record), "ROBLOX_API_KEY": "inherited-secret"},
            ):
                workflow.options.map_id = ""
                workflow.start()
                self.assertTrue(workflow.finished.wait(timeout=20.0))
                events = []
                while not workflow.events.empty():
                    events.append(workflow.events.get())
            # The only failure is the scripted server stage after the
            # conversion; the converter itself ran to completion.
            self.assertEqual(
                [kind for kind, _ in events if kind == "error"],
                ["error"],
                events,
            )
            recorded = (
                [
                    json.loads(line)
                    for line in record.read_text(encoding="utf-8").splitlines()
                    if '"converter"' in line
                ]
                if record.exists()
                else []
            )
        self.assertEqual(len(recorded), 1, f"the fake bot recorded nothing: {seen}")
        # The child received the key, trimmed, as one stdin line.
        self.assertEqual(recorded[0]["key"], key)
        # ...and not in argv or the environment it was given.
        self.assertNotIn(key, " ".join(str(part) for part in seen["argv"]))
        self.assertNotIn(key, json.dumps(seen["env"]))
        self.assertNotIn("ROBLOX_API_KEY", seen["env"])
        # The workflow forgets its copies once the key is on the pipe.
        self.assertEqual(workflow.options.api_key, "")
        self.assertEqual(workflow._api_key, "")

    def test_local_conversion_runs_with_no_key_and_writes_nothing_to_stdin(self):
        # A local provider with the advanced key opt-in off: no key is held, so
        # the conversion must still run and the key pipe must carry nothing.
        with tempfile.TemporaryDirectory(prefix="scprp-key-none-") as temp:
            root = Path(temp)
            (root / "fake_bot.py").write_text(FAKE_BOT, encoding="utf-8")
            (root / "fake_cloudflared.py").write_text(
                FAKE_CLOUDFLARED, encoding="utf-8"
            )
            (root / "map.rbxlx").write_text("<roblox/>", encoding="utf-8")
            record = root / "records.jsonl"
            workflow = self._one_shot_workflow(root, api_key="")
            self.assertEqual(workflow.options.api_key, "")
            seen: dict[str, object] = {}
            original_start = workflow.manager.start

            def start(name, command, env, stdin=None):
                process = original_start(name, command, env, stdin)
                if name == "converter":
                    seen["argv"] = list(command)
                    # Wrap the real stdin so this test sees what is written.
                    seen["written"] = []
                    real_stdin = process.stdin

                    class Recording:
                        def write(self, text):
                            seen["written"].append(text)
                            return real_stdin.write(text)

                        def flush(self):
                            return real_stdin.flush()

                        def close(self):
                            return real_stdin.close()

                        def fileno(self):
                            return real_stdin.fileno()

                    process.stdin = Recording()  # type: ignore[assignment]
                return process

            workflow.manager.start = start  # type: ignore[method-assign]
            with mock.patch.dict(os.environ, {"FAKE_RECORD": str(record)}):
                workflow.options.map_id = ""
                workflow.start()
                self.assertTrue(workflow.finished.wait(timeout=20.0))
                events = []
                while not workflow.events.empty():
                    events.append(workflow.events.get())
            # The conversion itself succeeded; only the scripted server stage
            # failed afterwards, so a missing key is not an error.
            self.assertEqual(
                [kind for kind, _ in events if kind == "error"],
                ["error"],
                events,
            )
            self.assertFalse(
                any(
                    "API key" in str(payload)
                    for kind, payload in events
                    if kind == "log"
                ),
                "a missing key must not raise a key error",
            )
            recorded = [
                json.loads(line)
                for line in record.read_text(encoding="utf-8").splitlines()
                if '"converter"' in line
            ]
        self.assertEqual(len(recorded), 1, f"the fake bot recorded nothing: {seen}")
        # The command still asks for the key on stdin ...
        self.assertIn("--api-key-stdin", seen["argv"])
        # ... and the stdin write sent nothing at all: no key line.
        self.assertEqual(seen["written"], [])
        self.assertEqual(recorded[0]["key"], "")
        # The workflow holds no key afterwards either.
        self.assertEqual(workflow.options.api_key, "")
        self.assertEqual(workflow._api_key, "")

    def test_linux_children_get_no_core_dump_and_only_their_pipes(self):
        if os.name != "posix":
            self.skipTest("Linux-only limits")
        import resource

        # `listdir` reads the directory without opening a descriptor of its own,
        # so what it lists is what the child holds; `ls` would add one.
        script = (
            "import os, resource; print(sorted(int(n) for n in os.listdir"
            "('/proc/self/fd'))); print(resource.getrlimit(resource.RLIMIT_CORE))"
        )
        with tempfile.TemporaryDirectory(prefix="scprp-fds-") as temp:
            manager = local_app.ProcessManager()
            keep = []
            for fd in range(3, 40):
                try:
                    keep.append(os.dup(fd))
                except OSError:
                    continue
            try:
                process = manager.start(
                    "converter",
                    (sys.executable, "-c", script),
                    local_app.child_environment(),
                )
                out = process.communicate(timeout=30)[0]
            finally:
                for fd in keep:
                    os.close(fd)
        lines = [line for line in str(out).splitlines() if line.strip()]
        # 0-2 are the child's own stdio; 3 is CPython's /proc/self/fd iterator,
        # which the child itself opens to answer the question above.
        self.assertEqual(lines[0].strip(), "[0, 1, 2, 3]", out)
        # The child cannot dump core, so no crash can write the key to disk.
        self.assertEqual(lines[1].strip(), "(0, 0)", out)
        self.assertIsNotNone(resource)

    def test_parent_disables_core_dumps_without_touching_the_hard_limit(self):
        if os.name != "posix":
            self.skipTest("Linux-only limits")
        import resource

        before = resource.getrlimit(resource.RLIMIT_CORE)
        try:
            resource.setrlimit(resource.RLIMIT_CORE, (before[1], before[1]))
            local_app.disable_core_dumps_parent()
            self.assertEqual(resource.getrlimit(resource.RLIMIT_CORE), (0, before[1]))
        finally:
            resource.setrlimit(resource.RLIMIT_CORE, before)

    def test_node_settings_default_and_round_trip(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "settings.json"
            with mock.patch.object(local_app, "settings_path", return_value=path):
                default = local_app.AppSettings.load()
                # A fresh install ships with exactly one node, already active.
                self.assertEqual(
                    local_app.default_nodes(),
                    [
                        {
                            "name": local_app.DEFAULT_NODE_NAME,
                            "url": local_app.DEFAULT_NODE_URL,
                        }
                    ],
                )
                self.assertEqual(default.nodes, local_app.default_nodes())
                self.assertEqual(default.active_node, local_app.DEFAULT_NODE_NAME)
                self.assertEqual(
                    default.active_node_entry(),
                    {
                        "name": local_app.DEFAULT_NODE_NAME,
                        "url": local_app.DEFAULT_NODE_URL,
                    },
                )
                self.assertEqual(default.node_url, local_app.DEFAULT_NODE_URL)
                self.assertEqual(
                    local_app.DEFAULT_NODE_URL, "https://hotfemboybaddies.duckdns.org"
                )
                self.assertEqual(default.provider, local_app.PROVIDER_NODE)
                self.assertFalse(default.hide_onboarding)
                settings = local_app.AppSettings(
                    provider=local_app.PROVIDER_NODE,
                    node_url="https://node.example",
                    data_dir=str(Path(temp) / "data"),
                )
                settings.save()
                loaded = local_app.AppSettings.load()
                self.assertEqual(loaded, settings)
                saved = path.read_text(encoding="utf-8")
                self.assertIn("https://node.example", saved)
                self.assertNotIn("token", saved)
                self.assertNotIn("code", saved)

    def test_map_alias_validation(self):
        self.assertEqual(local_app.normalize_map_alias("  Kitchen  "), "Kitchen")
        self.assertEqual(local_app.normalize_map_alias("   "), "")
        self.assertEqual(local_app.normalize_map_alias(None), None)
        self.assertEqual(local_app.normalize_map_alias(123), None)
        self.assertEqual(local_app.normalize_map_alias("x" * 81), None)
        self.assertEqual(local_app.normalize_map_alias("bad\nname"), None)
        self.assertEqual(local_app.normalize_map_alias("bad\x7fname"), None)
        self.assertEqual(
            local_app.normalize_map_alias("x" * local_app.MAX_MAP_ALIAS_LENGTH),
            "x" * local_app.MAX_MAP_ALIAS_LENGTH,
        )
        self.assertNotEqual(
            local_app.map_alias_key("node", "a", "map-1|node"),
            local_app.map_alias_key("node", "a|map-1", ""),
        )

    def test_map_aliases_survive_a_settings_reload(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "settings.json"
            key = local_app.map_alias_key(local_app.PROVIDER_MANUAL, "", "map-1")
            with mock.patch.object(local_app, "settings_path", return_value=path):
                settings = local_app.AppSettings(provider=local_app.PROVIDER_MANUAL)
                settings.map_aliases[key] = "My Place"
                settings.save()
                loaded = local_app.AppSettings.load()
                self.assertEqual(loaded.map_aliases, {key: "My Place"})
                raw = json.loads(path.read_text(encoding="utf-8"))
                raw["map_aliases"] = {key: "My Place", "bad": 7, "": "x"}
                path.write_text(json.dumps(raw), encoding="utf-8")
                cleaned = local_app.AppSettings.load()
                self.assertEqual(cleaned.map_aliases, {key: "My Place"})

    def test_default_provider_is_node_for_a_fresh_install(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "settings.json"
            with mock.patch.object(local_app, "settings_path", return_value=path):
                fresh = local_app.AppSettings.load()
            self.assertEqual(fresh.provider, local_app.PROVIDER_NODE)
            # Node mode is the default provider and it ships with a node, so
            # the first map can be converted with nothing added in Settings.
            self.assertEqual(fresh.nodes, local_app.default_nodes())
            self.assertEqual(fresh.nodes[0]["url"], local_app.DEFAULT_NODE_URL)
            self.assertEqual(fresh.active_node, local_app.DEFAULT_NODE_NAME)
            self.assertEqual(fresh.node_url, local_app.DEFAULT_NODE_URL)
            self.assertFalse(fresh.hide_onboarding)
            self.assertFalse(path.exists(), "loading settings must not create the file")

    def test_saved_provider_and_onboarding_preference_are_preserved(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "settings.json"
            with mock.patch.object(local_app, "settings_path", return_value=path):
                local_app.AppSettings(
                    provider=local_app.PROVIDER_MANUAL,
                    public_url="https://maps.example",
                    port=8787,
                    hide_onboarding=True,
                    data_dir=str(Path(temp) / "data"),
                ).save()
                loaded = local_app.AppSettings.load()
            self.assertEqual(loaded.provider, local_app.PROVIDER_MANUAL)
            # A fresh install now ships with one node; "no node configured" is
            # no longer the default state this test was written against.
            self.assertEqual(loaded.nodes, local_app.default_nodes())
            self.assertEqual(loaded.node_url, local_app.DEFAULT_NODE_URL)
            self.assertTrue(loaded.hide_onboarding)
            saved = json.loads(path.read_text(encoding="utf-8"))
            self.assertIs(saved["hide_onboarding"], True)

    def test_node_install_id_is_generated_once_and_private(self):
        with tempfile.TemporaryDirectory() as temp:
            data_dir = Path(temp) / "data"
            first = local_app.ensure_node_install(data_dir)
            path = local_app.node_install_path(data_dir)
            self.assertEqual(path.name, "node_install.json")
            stored = json.loads(path.read_text(encoding="utf-8"))
            self.assertEqual(set(stored), {"clientId"})
            self.assertEqual(stored["clientId"], first)
            self.assertGreaterEqual(len(first), 32)
            self.assertEqual(local_app.ensure_node_install(data_dir), first)
            self.assertEqual(
                json.loads(path.read_text(encoding="utf-8"))["clientId"], first
            )
            if os.name != "nt":
                self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o600)

    def test_node_session_file_only_holds_token_and_expiry(self):
        with tempfile.TemporaryDirectory() as temp:
            data_dir = Path(temp) / "data"
            local_app.save_node_session(
                data_dir, "session-secret", time.time() + 3600.0
            )
            path = local_app.node_session_path(data_dir)
            self.assertEqual(path.name, "node_session.json")
            stored = json.loads(path.read_text(encoding="utf-8"))
            self.assertEqual(set(stored), {"token", "expiresAt"})
            self.assertEqual(stored["token"], "session-secret")
            self.assertEqual(local_app.load_node_session(data_dir), stored)
            self.assertTrue(
                local_app.node_session_valid(local_app.load_node_session(data_dir))
            )
            if os.name != "nt":
                self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o600)
            local_app.save_node_session(data_dir, "old", time.time() - 10.0)
            self.assertFalse(
                local_app.node_session_valid(local_app.load_node_session(data_dir))
            )
            local_app.clear_node_session(data_dir)
            self.assertIsNone(local_app.load_node_session(data_dir))

    def test_node_import_rejects_oversize_place_file(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "huge.rbxlx"
            with path.open("wb") as handle:
                handle.truncate(local_app.MAX_NODE_IMPORT_BYTES + 1)
            with self.assertRaisesRegex(local_app.WorkflowError, "100 MB"):
                local_app.read_node_import(path)

    def test_settings_migrate_legacy_node_url(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "settings.json"
            with mock.patch.object(local_app, "settings_path", return_value=path):
                path.write_text(
                    json.dumps(
                        {
                            "node_url": "https://old.example/base/",
                            "provider": local_app.PROVIDER_NODE,
                        }
                    ),
                    encoding="utf-8",
                )
                loaded = local_app.AppSettings.load()
                self.assertEqual(
                    loaded.nodes,
                    [
                        {
                            "name": local_app.DEFAULT_NODE_NAME,
                            "url": "https://old.example/base",
                        }
                    ],
                )
                self.assertEqual(loaded.active_node, local_app.DEFAULT_NODE_NAME)
                self.assertEqual(loaded.node_url, "https://old.example/base")
                loaded.save()
                self.assertEqual(local_app.AppSettings.load(), loaded)
                saved = json.loads(path.read_text(encoding="utf-8"))
                self.assertEqual(saved["active_node"], local_app.DEFAULT_NODE_NAME)
                self.assertEqual(saved["nodes"], loaded.nodes)

    def test_named_nodes_are_validated_and_persisted(self):
        nodes = [
            {"name": "Main", "url": "http://127.0.0.1:9101/"},
            {"name": "Backup", "url": "https://backup.example"},
        ]
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "settings.json"
            with mock.patch.object(local_app, "settings_path", return_value=path):
                settings = local_app.AppSettings(
                    nodes=nodes,
                    active_node="Backup",
                    node_url="https://backup.example",
                )
                settings.save()
                loaded = local_app.AppSettings.load()
                self.assertEqual(
                    loaded.nodes,
                    [
                        {"name": "Main", "url": "http://127.0.0.1:9101"},
                        {"name": "Backup", "url": "https://backup.example"},
                    ],
                )
                self.assertEqual(loaded.active_node, "Backup")
                self.assertEqual(loaded.node_url, "https://backup.example")
                self.assertEqual(loaded.active_node_url, "https://backup.example")
                self.assertTrue(loaded.set_active_node("Main"))
                self.assertEqual(loaded.node_url, "http://127.0.0.1:9101")
                self.assertFalse(loaded.set_active_node("Missing"))

    def test_node_list_validation_refuses_duplicates_and_bad_urls(self):
        first = {"name": "Alpha", "url": "https://alpha.example"}
        with self.assertRaisesRegex(local_app.WorkflowError, "already used"):
            local_app.parse_node_entries(
                [first, {"name": "alpha", "url": "https://beta.example"}], strict=True
            )
        with self.assertRaisesRegex(local_app.WorkflowError, "already used"):
            local_app.parse_node_entries(
                [first, {"name": "Beta", "url": "https://alpha.example/"}], strict=True
            )
        with self.assertRaisesRegex(local_app.WorkflowError, "Invalid node URL"):
            local_app.parse_node_entries(
                [{"name": "Beta", "url": "http://public.example"}], strict=True
            )
        with self.assertRaisesRegex(local_app.WorkflowError, "at least one node"):
            local_app.parse_node_entries([], strict=True)
        self.assertEqual(
            local_app.parse_node_entries([first]), [first], "valid URLs are normalized"
        )

    def test_legacy_node_credentials_migrate_to_active_node(self):
        with tempfile.TemporaryDirectory() as temp:
            data_dir = Path(temp) / "data"
            client_id = local_app.ensure_node_install(data_dir)
            local_app.save_node_session(data_dir, "legacy-token", time.time() + 3600.0)
            legacy_install = local_app.node_install_path(data_dir)
            legacy_session = local_app.node_session_path(data_dir)
            self.assertTrue(legacy_install.exists())
            self.assertTrue(legacy_session.exists())

            url = "https://node.example"
            local_app.migrate_legacy_node_state(data_dir, url)
            self.assertFalse(legacy_install.exists())
            self.assertFalse(legacy_session.exists())
            self.assertEqual(local_app.load_node_install(data_dir, url), client_id)
            self.assertEqual(
                local_app.load_node_session(data_dir, url)["token"], "legacy-token"
            )
            self.assertTrue(local_app.node_state_exists(data_dir, url))
            self.assertIsNone(
                local_app.load_node_session(data_dir, "https://other.example")
            )

    def test_node_credentials_are_isolated_per_url(self):
        with tempfile.TemporaryDirectory() as temp:
            data_dir = Path(temp) / "data"
            first = "https://first.example"
            second = "https://second.example"
            first_id = local_app.ensure_node_install(data_dir, first)
            second_id = local_app.ensure_node_install(data_dir, second)
            self.assertNotEqual(first_id, second_id)
            local_app.save_node_session(
                data_dir, "token-one", time.time() + 3600.0, first
            )
            local_app.save_node_session(
                data_dir, "token-two", time.time() + 3600.0, second
            )

            self.assertEqual(local_app.load_node_install(data_dir, first), first_id)
            self.assertEqual(local_app.load_node_install(data_dir, second), second_id)
            self.assertEqual(
                local_app.load_node_session(data_dir, first)["token"], "token-one"
            )
            self.assertEqual(
                local_app.load_node_session(data_dir, second)["token"], "token-two"
            )
            self.assertNotEqual(local_app.node_key(first), local_app.node_key(second))
            self.assertFalse(
                local_app.node_state_exists(data_dir, "https://third.example")
            )
            if os.name != "nt":
                for name in (
                    local_app.NODE_INSTALLS_FILENAME,
                    local_app.NODE_SESSIONS_FILENAME,
                ):
                    self.assertEqual(
                        stat.S_IMODE((data_dir / name).stat().st_mode), 0o600
                    )

            local_app.clear_node_session(data_dir, first)
            self.assertIsNone(local_app.load_node_session(data_dir, first))
            self.assertEqual(
                local_app.load_node_session(data_dir, second)["token"], "token-two"
            )

    def test_conversion_quality_report_uses_only_recorded_counts(self):
        counts = {
            "union_box": 2,
            "union_rebuilt": 7,
            "union_whole_shapes": 1,
            "union_shapes_unreadable": 3,
            "terrain_meshes": 4,
            "terrain_colliders": 12,
            "terrain_new_uploads": 5,
            "terrain_in_review": 2,
            "double_sided_fixed": 6,
            "mesh_shape_colliders": 8,
            "pbr_approximation": 9,
            "negate_skipped": 10,
        }
        lines = local_app.conversion_quality_lines({"issueCounts": counts})
        joined = " | ".join(lines)
        for expected in (
            "Unions: 2 union boxes, 7 rebuilt unions, 1 whole-shape union, "
            "3 unreadable union shapes",
            "Terrain: 4 terrain mesh assets, 12 terrain colliders, "
            "5 new uploads, 2 review-pending assets",
            "Fixes: 6 double-sided fixes",
            "Shape colliders: 8 mesh shape colliders",
            "Unsupported / approximations: 9 PBR approximations, "
            "10 skipped cut-outs",
        ):
            self.assertIn(expected, joined)
        self.assertEqual(len(lines), 5, lines)
        self.assertNotIn("union_meshes", joined)

    def test_conversion_quality_report_ignores_absent_and_untrusted_values(self):
        secret = "node-secret-token-1234"
        for metadata in (
            None,
            {},
            "not metadata",
            42,
            {"issueCounts": "not counts"},
            {"issueCounts": {}},
        ):
            with self.subTest(metadata=metadata):
                self.assertEqual(local_app.conversion_quality_lines(metadata), [])
        # Local meta.json uses snake_case; unknown keys and non-count values
        # never become display text, so no credential can leak into the report.
        lines = local_app.conversion_quality_lines(
            {
                "issue_counts": {
                    "union_box": 0,
                    "union_box_secret": secret,
                    "union_rebuilt": True,
                    "terrain_meshes": "oops",
                    "mesh_shape_colliders": -1,
                }
            }
        )
        self.assertEqual(lines, ["Unions: 0 union boxes"])
        self.assertNotIn(secret, " ".join(lines))
        self.assertEqual(
            local_app.conversion_quality_lines(
                {"issueCounts": {"double_sided_fixed": 1}}
            ),
            ["Fixes: 1 double-sided fix"],
        )

    @contextlib.contextmanager
    def _frozen(self, meipass: Path | str, executable: Path):
        """Patch the ``sys`` state a PyInstaller one-file build presents."""
        with mock.patch.object(local_app.sys, "frozen", True, create=True):
            with mock.patch.object(
                local_app.sys, "_MEIPASS", str(meipass), create=True
            ):
                with mock.patch.object(
                    local_app.sys, "executable", str(executable), create=True
                ):
                    yield

    @unittest.skipUnless(os.name == "posix", "the executable bit is POSIX-specific")
    def test_bundled_bot_dirs_restores_the_executable_bit(self):
        # PyInstaller unpacks bundled data read-only and can strip the
        # executable bit; a non-executable bot fails at launch, and the GUI
        # installs have no console to say why.
        with tempfile.TemporaryDirectory() as temp:
            meipass = Path(temp).resolve()
            for name in ("bot", "scprp-map-bot"):
                path = meipass / name
                path.write_text("#!stub\n", encoding="utf-8")
                path.chmod(0o400)
            with self._frozen(meipass, meipass / "app"):
                self.assertEqual(local_app.bundled_bot_dirs(), [meipass])
            for name in ("bot", "scprp-map-bot"):
                self.assertTrue(os.stat(meipass / name).st_mode & 0o111, name)

    def test_bundled_bot_dirs_leaves_a_directory_alone(self):
        with tempfile.TemporaryDirectory() as temp:
            meipass = Path(temp).resolve()
            (meipass / "bot").mkdir()
            with self._frozen(meipass, meipass / "app"):
                self.assertEqual(local_app.bundled_bot_dirs(), [meipass])
            self.assertTrue((meipass / "bot").is_dir())

    # --- find_bot: frozen release executables bundle the bot as data ---------
    def _isolate_find_bot(self):
        """Pin every ambient bot source except the one a test sets up.

        ``find_bot`` also looks beside ``local_app.py`` and in ``target/``,
        which may hold a real bot in this checkout, and ``PATH``. All three are
        emptied so only the test's own state can answer.
        """
        temp = tempfile.TemporaryDirectory(prefix="scprp-find-bot-")
        self.addCleanup(temp.cleanup)
        empty = Path(temp.name) / "empty"
        empty.mkdir()
        for patcher in (
            mock.patch.dict(os.environ, {}, clear=False),
            mock.patch.object(local_app, "__file__", str(empty / "local_app.py")),
            mock.patch.object(local_app.shutil, "which", return_value=None),
        ):
            patcher.start()
            self.addCleanup(patcher.stop)
        os.environ.pop("SCPRP_MAP_BOT_BIN", None)
        self.which = local_app.shutil.which

    def _fake_bot(self, directory: Path, name: str = "bot") -> Path:
        path = directory / name
        path.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        path.chmod(0o755)
        return path

    def test_bundled_bot_dirs_empty_for_a_source_run(self):
        with mock.patch.object(local_app.sys, "frozen", False, create=True):
            with mock.patch.object(local_app.sys, "_MEIPASS", "", create=True):
                self.assertEqual(local_app.bundled_bot_dirs(), [])

    def test_bundled_bot_dirs_puts_unpacking_first_and_deduplicates(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp).resolve()
            other = root / "other"
            other.mkdir()
            with self._frozen(root, other / "app"):
                # sys._MEIPASS is where the bundle is unpacked, so it comes
                # before the folder the user ran the executable from.
                self.assertEqual(local_app.bundled_bot_dirs(), [other, root])
            with self._frozen(root, root / "app"):
                self.assertEqual(local_app.bundled_bot_dirs(), [root])

    def test_find_bot_prefers_the_bundled_copy_in_a_frozen_build(self):
        self._isolate_find_bot()
        with tempfile.TemporaryDirectory() as temp:
            meipass = Path(temp).resolve()
            bundled = self._fake_bot(meipass)
            elsewhere = mock.Mock(return_value="/somewhere/else/bot")
            self.which.side_effect = elsewhere
            with self._frozen(meipass, meipass / "there"):
                self.assertEqual(local_app.find_bot(), bundled.resolve())
            elsewhere.assert_not_called()

    def test_find_bot_finds_a_bot_beside_the_frozen_executable(self):
        self._isolate_find_bot()
        with tempfile.TemporaryDirectory() as temp:
            install = Path(temp).resolve()
            exe = install / ("bot-dir-app.exe" if os.name == "nt" else "bot-dir-app")
            exe.write_text("", encoding="utf-8")
            sibling = self._fake_bot(install, "bot.exe" if os.name == "nt" else "bot")
            with self._frozen(install / "no-such-unpack", exe):
                self.assertEqual(local_app.find_bot(), sibling.resolve())

    def test_windows_user_sid_parses_whoami_csv(self):
        """The SID parser runs only on Windows, so exercise it here.

        A Rust-style `str.trim_matches('"')` slipped in unnoticed because every
        Linux test passed; the first real Windows launch crashed. This pins the
        parsing against whoami's actual `/fo csv` output.
        """
        result = mock.Mock(stdout='"PC\\\\trader","S-1-5-21-1-2-3-1001"\r\n')
        with mock.patch.object(local_app.subprocess, "run", return_value=result):
            local_app.windows_user_sid.cache_clear()
            self.addCleanup(local_app.windows_user_sid.cache_clear)
            # os.name is "posix" here; the parser itself must still work.
            self.assertEqual(local_app.windows_user_sid(), "S-1-5-21-1-2-3-1001")

    def test_find_bot_uses_path_only_after_the_other_sources(self):
        self._isolate_find_bot()
        with tempfile.TemporaryDirectory() as temp:
            bin_dir = Path(temp).resolve()
            on_path = self._fake_bot(bin_dir)
            self.which.side_effect = lambda name: (
                str(on_path) if name == "bot" else None
            )
            with mock.patch.object(local_app.sys, "frozen", False, create=True):
                # Nothing beside local_app.py or in target/: PATH answers.
                self.assertEqual(local_app.find_bot(), on_path.resolve())
                self.assertEqual(self.which.call_args_list[-1], mock.call("bot"))
                # A sibling of local_app.py must win over PATH.
                sibling = self._fake_bot(Path(local_app.__file__).parent)
                self.addCleanup(sibling.unlink, missing_ok=True)
                self.assertEqual(local_app.find_bot(), sibling.resolve())
                sibling.unlink()
            # The bots lived in deleted temporary folders, and PATH now
            # answers nothing: no bot at all.
            self.which.side_effect = None
            self.which.return_value = None
            self.assertIsNone(local_app.find_bot())

    def test_find_bot_explicit_argument_beats_everything_else(self):
        self._isolate_find_bot()
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp).resolve()
            bundled = self._fake_bot(root, "bundled-bot")
            chosen = self._fake_bot(root, "chosen-bot")
            self.which.side_effect = lambda name: "/usr/bin/bot"
            with self._frozen(root, root / "app"):
                self.assertEqual(local_app.find_bot(str(chosen)), chosen.resolve())
                os.environ["SCPRP_MAP_BOT_BIN"] = str(bundled)
                self.addCleanup(os.environ.pop, "SCPRP_MAP_BOT_BIN", None)
                self.assertEqual(local_app.find_bot(), bundled.resolve())
                self.assertEqual(
                    local_app.find_bot(Path(str(chosen))), chosen.resolve()
                )
                # A missing --bot falls through to the next source instead of
                # failing, so the GUI still starts with the bundled converter.
                self.assertEqual(
                    local_app.find_bot(str(root / "absent")), bundled.resolve()
                )

    def test_print_bot_reports_without_opening_a_window(self):
        self._isolate_find_bot()
        with tempfile.TemporaryDirectory() as temp:
            bundled = self._fake_bot(Path(temp).resolve())
            out = io.StringIO()
            with self._frozen(bundled.parent, bundled.parent / "app"):
                with mock.patch.object(
                    local_app,
                    "LocalApp",
                    side_effect=AssertionError("opened a window"),
                ):
                    with contextlib.redirect_stdout(out):
                        self.assertEqual(local_app.main(["--print-bot"]), 0)
            self.assertEqual(out.getvalue(), "bot: bot\n")
            # The probe reports a missing bot honestly instead of exiting 0.
            out = io.StringIO()
            with mock.patch.object(local_app.sys, "frozen", False, create=True):
                with contextlib.redirect_stdout(out):
                    self.assertEqual(local_app.main(["--print-bot"]), 1)
            self.assertEqual(out.getvalue(), "bot: not found\n")

    def test_bundled_bot_names_start_with_the_exe_form(self):
        # The release bundle ships the bot as ``bot``/``bot.exe``
        # (``packaging/scprp-map-importer.spec``), so those come first.
        self.assertEqual(local_app.BOT_BINARY_NAMES[0], "bot.exe")
        self.assertEqual(local_app.BOT_BINARY_NAMES[1], "bot")


class WorkflowTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="scprp-local-app-test-")
        self.workflow: local_app.LocalWorkflow | None = None
        self.root = Path(self.temp.name)
        self.bot = self.root / "fake_bot.py"
        self.cloudflared = self.root / "fake_cloudflared.py"
        self.record = self.root / "records.jsonl"
        self.input = self.root / "map.rbxlx"
        self.addon = self.root / "data" / "addons" / "map-scprp.lua"
        self.bot.write_text(FAKE_BOT, encoding="utf-8")
        self.cloudflared.write_text(FAKE_CLOUDFLARED, encoding="utf-8")
        self.input.write_text("<roblox/>", encoding="utf-8")

    def tearDown(self):
        if self.workflow is not None:
            self.workflow.stop()
            self.workflow.finished.wait(timeout=8.0)
            self.workflow.manager.stop_all()
        self.temp.cleanup()

    def options(self, **overrides) -> local_app.WorkflowOptions:
        values = dict(
            bot_command=(sys.executable, str(self.bot)),
            input_path=self.input,
            data_dir=self.root / "data",
            addon_output=self.addon,
            api_key="  desktop-secret  ",
            provider=local_app.PROVIDER_CLOUDFLARE,
            cloudflared_command=(sys.executable, str(self.cloudflared)),
            port=0,
            creator_group_id="123456789",
        )
        values.update(overrides)
        return local_app.WorkflowOptions(**values)

    def test_cloudflare_binds_before_tunnel_and_keeps_the_key_out(self):
        emitted: list[tuple[str, object]] = []
        self.workflow = local_app.LocalWorkflow(
            self.options(), lambda kind, payload: emitted.append((kind, payload))
        )
        env = {
            "FAKE_RECORD": str(self.record),
            "FAKE_LEAK_KEY": "1",
            "ROBLOX_API_KEY": "inherited-secret",
        }
        with mock.patch.dict(os.environ, env):
            self.workflow.start()
            ready, _ = wait_event(self.workflow, "ready")
            self.assertEqual(
                ready["publicUrl"], "https://test-tunnel.trycloudflare.com"
            )
            script = self.addon.read_text(encoding="utf-8")
            self.assertIn("https://test-tunnel.trycloudflare.com", script)
            self.assertNotIn("desktop-secret", script)
            self.assertNotIn("inherited-secret", script)
            records = read_records(self.record)
            self.assertEqual(
                [record["kind"] for record in records],
                ["converter", "server", "tunnel"],
            )
            converter, server, tunnel = records
            self.assertEqual(converter["key"], "desktop-secret")
            self.assertIsNone(converter["inherited_key"])
            self.assertNotIn("desktop-secret", converter["argv"])
            self.assertNotIn("inherited-secret", converter["argv"])
            self.assertIn("--api-key-stdin", converter["argv"])
            self.assertIn("--creator-group-id", converter["argv"])
            self.assertIsNone(server["key"])
            self.assertIn("--public-url-stdin", server["argv"])
            self.assertNotIn("--public-url", server["argv"])
            self.assertIsNone(tunnel["key"])
            self.assertIsNone(tunnel["token_env"])
            self.assertIsNone(tunnel["token_file_env"])
            self.assertEqual(tunnel["config"], local_app.cloudflared_empty_config())
            server_bind = server["argv"][server["argv"].index("--bind") + 1]
            self.assertIn(f"http://{server_bind}", tunnel["argv"])
            self.assertTrue(
                any(
                    kind == "log" and "[redacted]" in str(payload)
                    for kind, payload in emitted
                )
            )
            self.assertFalse(
                any("desktop-secret" in str(payload) for _, payload in emitted)
            )
            if os.name != "nt":
                self.assertEqual(
                    stat.S_IMODE(self.options().data_dir.stat().st_mode), 0o700
                )
                self.assertEqual(stat.S_IMODE(self.addon.stat().st_mode), 0o600)
            self.workflow.stop()
            self.assertTrue(self.workflow.finished.wait(timeout=8.0))
            self.assertEqual(self.workflow.options.api_key, "")
            self.assertEqual(self.workflow._api_key, "")
            self.assertEqual(self.workflow.manager.snapshot(), {})

    def test_remove_text_reaches_the_local_server_command(self):
        emitted: list[tuple[str, object]] = []
        self.workflow = local_app.LocalWorkflow(
            self.options(
                provider=local_app.PROVIDER_MANUAL,
                port=8787,
                public_url="https://maps.example",
                remove_sign_text=True,
            ),
            lambda kind, payload: emitted.append((kind, payload)),
        )
        with mock.patch.dict(
            os.environ,
            {"FAKE_RECORD": str(self.record), "FAKE_LEAK_KEY": "1"},
        ):
            self.workflow.start()
            ready, _ = wait_event(self.workflow, "ready")
        self.assertEqual(ready["publicUrl"], "https://maps.example")
        records = read_records(self.record)
        server = [record for record in records if record["kind"] == "server"][0]
        self.assertIn("--remove-text", server["argv"])
        self.assertNotIn("--remove-text", records[0]["argv"])

    def test_signs_probe_reads_help_without_running_a_server(self):
        with mock.patch.dict(
            os.environ,
            {
                "FAKE_RECORD": str(self.record),
                "FAKE_BOT_HELP": "usage: bot local-serve [--signs] [--remove-text]",
            },
        ):
            self.assertTrue(
                local_app.local_serve_supports_signs((sys.executable, str(self.bot)))
            )
        self.assertEqual(read_records(self.record), [])

    def test_old_bot_has_no_signs_flag_and_unknown_help_fails_clearly(self):
        bot = (sys.executable, str(self.bot))
        with mock.patch.dict(
            os.environ, {"FAKE_BOT_HELP": "usage: bot local-serve [--remove-text]"}
        ):
            self.assertFalse(local_app.local_serve_supports_signs(bot))
        with mock.patch.dict(os.environ, {"FAKE_BOT_HELP": ""}):
            with self.assertRaises(local_app.WorkflowError) as caught:
                local_app.local_serve_supports_signs(bot)
        self.assertIn("refusing to change sign text blindly", str(caught.exception))

    def test_unchecked_signs_flag_only_reaches_supporting_bots(self):
        for help_text, expect_signs in (
            ("usage: bot local-serve [--signs] [--remove-text]", True),
            ("usage: bot local-serve [--remove-text]", False),
        ):
            with self.subTest(help=help_text):
                self.record.unlink(missing_ok=True)
                workflow = local_app.LocalWorkflow(
                    self.options(
                        provider=local_app.PROVIDER_MANUAL,
                        port=8787,
                        public_url="https://maps.example",
                        remove_sign_text=False,
                    ),
                    lambda _kind, _payload: None,
                )
                self.workflow = workflow
                with mock.patch.dict(
                    os.environ,
                    {"FAKE_RECORD": str(self.record), "FAKE_BOT_HELP": help_text},
                ):
                    workflow.start()
                    wait_event(workflow, "ready")
                servers = [
                    record
                    for record in read_records(self.record)
                    if record["kind"] == "server"
                ]
                self.assertEqual(len(servers), 1, "help probe started a server")
                self.assertEqual(("--signs" in servers[0]["argv"]), expect_signs)
                self.assertNotIn("--remove-text", servers[0]["argv"])
                workflow.stop()
                workflow.finished.wait(timeout=8.0)
                workflow.manager.stop_all()

    def test_signs_flag_is_sent_only_to_a_bot_that_advertises_it(self):
        """Regression: fake old/new bots drive the local-serve --signs flag."""
        bot = (sys.executable, str(self.bot))
        old_help = "usage: bot local-serve [--remove-text]"
        new_help = "usage: bot local-serve [--signs] [--remove-text]"
        with mock.patch.dict(os.environ, {"FAKE_BOT_HELP": old_help}):
            self.assertFalse(local_app.local_serve_supports_signs(bot))
        with mock.patch.dict(os.environ, {"FAKE_BOT_HELP": new_help}):
            self.assertTrue(local_app.local_serve_supports_signs(bot))

        old_cmd = local_app.build_serve_command(
            bot, Path("data"), "abc123", Path("map.lua"), 0, False, False
        )
        new_cmd = local_app.build_serve_command(
            bot, Path("data"), "abc123", Path("map.lua"), 0, False, True
        )
        self.assertNotIn("--signs", old_cmd)
        self.assertNotIn("--remove-text", old_cmd)
        self.assertIn("--signs", new_cmd)
        self.assertNotIn("--remove-text", new_cmd)
        stripped = local_app.build_serve_command(
            bot, Path("data"), "abc123", Path("map.lua"), 0, True, True
        )
        self.assertIn("--remove-text", stripped)
        self.assertNotIn("--signs", stripped)

    def test_unknown_signs_capability_cannot_start_a_server(self):
        workflow = local_app.LocalWorkflow(
            self.options(
                provider=local_app.PROVIDER_MANUAL,
                port=8787,
                public_url="https://maps.example",
                remove_sign_text=False,
            ),
            lambda _kind, _payload: None,
        )
        self.workflow = workflow
        with mock.patch.dict(
            os.environ,
            {"FAKE_RECORD": str(self.record), "FAKE_BOT_HELP": ""},
        ):
            workflow.start()
            payload, _seen = wait_event(workflow, "error", allow_errors=True)
        self.assertIn("refusing to change sign text blindly", str(payload))
        self.assertFalse(
            [r for r in read_records(self.record) if r["kind"] == "server"]
        )

    def test_named_tunnel_uses_private_token_file_and_configured_hostname(self):
        emitted: list[tuple[str, object]] = []
        self.workflow = local_app.LocalWorkflow(
            self.options(
                provider=local_app.PROVIDER_NAMED,
                public_url="https://maps.example/",
                tunnel_token="  named-tunnel-secret  ",
                port=8787,
            ),
            lambda kind, payload: emitted.append((kind, payload)),
        )
        with mock.patch.dict(
            os.environ,
            {
                "FAKE_RECORD": str(self.record),
                "FAKE_LEAK_TUNNEL_TOKEN": "1",
                "TUNNEL_TOKEN": "inherited-token",
            },
        ):
            self.workflow.start()
            ready, _ = wait_event(self.workflow, "ready")
            self.assertEqual(ready["publicUrl"], "https://maps.example")
            records = read_records(self.record)
            self.assertEqual(
                [record["kind"] for record in records],
                ["converter", "server", "tunnel"],
            )
            tunnel = records[2]
            self.assertEqual(tunnel["token"], "named-tunnel-secret")
            self.assertEqual(tunnel["config"], local_app.cloudflared_empty_config())
            self.assertIsNone(tunnel["token_env"])
            self.assertIsNone(tunnel["token_file_env"])
            self.assertIn("run", tunnel["argv"])
            self.assertIn("--token-file", tunnel["argv"])
            self.assertNotIn("--token", tunnel["argv"])
            self.assertNotIn("named-tunnel-secret", tunnel["argv"])
            token_file = Path(str(tunnel["token_file"]))
            self.assertFalse(token_file.exists(), "token file survived startup")
            self.assertFalse(
                token_file.parent.exists(), "token directory survived startup"
            )
            if os.name != "nt":
                self.assertEqual(tunnel["token_mode"], 0o600)
                self.assertEqual(tunnel["token_dir_mode"], 0o700)
            self.assertTrue(
                any(
                    kind == "log" and "[redacted]" in str(payload)
                    for kind, payload in emitted
                )
            )
            self.assertFalse(
                any("named-tunnel-secret" in str(payload) for _, payload in emitted)
            )
            self.workflow.stop()
            self.assertTrue(self.workflow.finished.wait(timeout=8.0))
            self.assertEqual(self.workflow.manager.snapshot(), {})

    def test_shutdown_output_is_redacted_before_secrets_are_cleared(self):
        if os.name == "nt":
            self.skipTest(
                "Windows terminate does not run the fake child's SIGTERM handler"
            )
        emitted: list[tuple[str, object]] = []
        self.workflow = local_app.LocalWorkflow(
            self.options(
                provider=local_app.PROVIDER_NAMED,
                public_url="https://maps.example",
                tunnel_token="named-tunnel-secret",
                port=8787,
            ),
            lambda kind, payload: emitted.append((kind, payload)),
        )
        with mock.patch.dict(
            os.environ,
            {
                "FAKE_RECORD": str(self.record),
                "FAKE_LEAK_TUNNEL_ON_STOP": "1",
            },
        ):
            self.workflow.start()
            wait_event(self.workflow, "ready")
            self.workflow.stop()
            self.assertTrue(self.workflow.finished.wait(timeout=8.0))
            self.assertFalse(
                any("named-tunnel-secret" in str(payload) for _, payload in emitted)
            )
            self.assertTrue(
                any(
                    kind == "log" and "shutdown token=[redacted]" in str(payload)
                    for kind, payload in emitted
                )
            )
            self.assertEqual(self.workflow._tunnel_token, "")

    def test_named_tunnel_rejects_cloudflared_without_token_file_support(self):
        self.workflow = local_app.LocalWorkflow(
            self.options(
                provider=local_app.PROVIDER_NAMED,
                public_url="https://maps.example",
                tunnel_token="named-tunnel-secret",
                port=8787,
            ),
            lambda _kind, _payload: None,
        )
        with mock.patch.dict(
            os.environ,
            {
                "FAKE_RECORD": str(self.record),
                "FAKE_CLOUDFLARED_VERSION": "2025.3.9",
            },
        ):
            self.workflow.start()
            _, seen = wait_event(self.workflow, "stopped", allow_errors=True)
            self.assertTrue(
                any(
                    kind == "error" and "2025.4.0" in str(payload)
                    for kind, payload in seen
                )
            )
            self.assertEqual(
                [record["kind"] for record in read_records(self.record)],
                ["converter", "server"],
            )
            self.assertEqual(self.workflow.manager.snapshot(), {})

    def test_named_tunnel_failure_removes_the_token_file(self):
        options = self.options(
            provider=local_app.PROVIDER_NAMED,
            public_url="https://maps.example",
            tunnel_token="named-tunnel-secret",
            port=8787,
        )
        self.workflow = local_app.LocalWorkflow(options, lambda _kind, _payload: None)
        with mock.patch.dict(
            os.environ,
            {"FAKE_RECORD": str(self.record), "FAKE_TUNNEL_FAIL": "1"},
        ):
            self.workflow.start()
            _, seen = wait_event(self.workflow, "stopped", allow_errors=True)
            self.assertTrue(any(kind == "error" for kind, _ in seen))
            self.assertTrue(self.workflow.finished.wait(timeout=8.0))
            tunnel = read_records(self.record)[2]
            token_file = Path(str(tunnel["token_file"]))
            self.assertFalse(token_file.exists())
            self.assertFalse(token_file.parent.exists())
            self.assertEqual(options.tunnel_token, "")
            self.assertEqual(self.workflow._tunnel_token, "")
            self.assertEqual(self.workflow.manager.snapshot(), {})

    def test_manual_public_url_skips_cloudflared(self):
        self.workflow = local_app.LocalWorkflow(
            self.options(
                provider=local_app.PROVIDER_MANUAL,
                public_url="https://maps.example/",
                cloudflared_command=(),
                port=8787,
            ),
            lambda _kind, _payload: None,
        )
        with mock.patch.dict(os.environ, {"FAKE_RECORD": str(self.record)}):
            self.workflow.start()
            ready, _ = wait_event(self.workflow, "ready")
            self.assertEqual(ready["publicUrl"], "https://maps.example")
            records = read_records(self.record)
            self.assertEqual(
                [record["kind"] for record in records], ["converter", "server"]
            )
            self.assertIn("--public-url-stdin", records[1]["argv"])
            self.workflow.stop()
            self.assertTrue(self.workflow.finished.wait(timeout=8.0))
            self.assertEqual(self.workflow.manager.snapshot(), {})

    def test_conversion_failure_reports_and_cleans_up(self):
        self.workflow = local_app.LocalWorkflow(
            self.options(), lambda _kind, _payload: None
        )
        with mock.patch.dict(
            os.environ, {"FAKE_RECORD": str(self.record), "FAKE_FAIL": "1"}
        ):
            self.workflow.start()
            _, seen = wait_event(self.workflow, "stopped", allow_errors=True)
            self.assertTrue(any(kind == "error" for kind, _ in seen))
            self.assertTrue(self.workflow.finished.wait(timeout=8.0))
            self.assertEqual(self.workflow.manager.snapshot(), {})
            self.assertEqual(
                [record["kind"] for record in read_records(self.record)], ["converter"]
            )

    def test_bind_failure_never_starts_the_tunnel(self):
        self.workflow = local_app.LocalWorkflow(
            self.options(), lambda _kind, _payload: None
        )
        with mock.patch.dict(
            os.environ, {"FAKE_RECORD": str(self.record), "FAKE_BIND_FAIL": "1"}
        ):
            self.workflow.start()
            _, seen = wait_event(self.workflow, "stopped", allow_errors=True)
            self.assertTrue(any(kind == "error" for kind, _ in seen))
            self.assertTrue(self.workflow.finished.wait(timeout=8.0))
            self.assertEqual(self.workflow.manager.snapshot(), {})
            self.assertEqual(
                [record["kind"] for record in read_records(self.record)],
                ["converter", "server"],
            )

    def test_stop_during_conversion_kills_the_child(self):
        self.workflow = local_app.LocalWorkflow(
            self.options(), lambda _kind, _payload: None
        )
        with mock.patch.dict(
            os.environ, {"FAKE_RECORD": str(self.record), "FAKE_DELAY": "1"}
        ):
            self.workflow.start()
            deadline = time.monotonic() + 5.0
            while time.monotonic() < deadline:
                if "converter" in self.workflow.manager.snapshot():
                    break
                time.sleep(0.02)
            else:
                self.fail("converter did not start")
            self.workflow.stop()
            self.assertTrue(self.workflow.finished.wait(timeout=8.0))
            self.assertEqual(self.workflow.manager.snapshot(), {})


class NodeWorkflowTests(unittest.TestCase):
    """Node mode uses the local HTTP stand-in and never runs the bot binary."""

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="scprp-node-app-test-")
        self.root = Path(self.temp.name)
        self.bot = self.root / "fake_bot.py"
        self.bot.write_text(FAKE_BOT, encoding="utf-8")
        self.input = self.root / "map.rbxlx"
        self.raw_map = b"<roblox>fake-place-bytes</roblox>"
        self.input.write_bytes(self.raw_map)
        self.records = self.root / "records.jsonl"
        self.workflow: local_app.LocalWorkflow | None = None
        self.node = start_fake_node()
        notifier = mock.patch.object(local_app, "desktop_notify", return_value=True)
        self.notifier = notifier.start()
        self.addCleanup(notifier.stop)

    def tearDown(self):
        if self.workflow is not None:
            self.workflow.stop()
            self.workflow.finished.wait(timeout=8.0)
            self.workflow.manager.stop_all()
        stop_fake_node(self.node)
        self.temp.cleanup()

    def options(self, **overrides) -> local_app.WorkflowOptions:
        values: dict[str, object] = dict(
            bot_command=(sys.executable, str(self.bot)),
            input_path=self.input,
            data_dir=self.root / "data",
            addon_output=self.root / "data" / "addons" / "node-scprp.lua",
            api_key="desktop-secret",
            provider=local_app.PROVIDER_NODE,
            node_url=self.node.base_url,
        )
        values.update(overrides)
        return local_app.WorkflowOptions(**values)

    def start_workflow(self, options, timeout: float = 10.0):
        emitted: list[tuple[str, object]] = []
        self.workflow = local_app.LocalWorkflow(
            options, lambda kind, payload: emitted.append((kind, payload))
        )
        # Any local conversion would fail immediately, proving node mode skips it.
        env = {"FAKE_RECORD": str(self.records), "FAKE_FAIL": "1"}
        with mock.patch.dict(os.environ, env):
            self.workflow.start()
            ready, seen = wait_event(self.workflow, "ready", timeout=timeout)
        return ready, emitted, seen

    def start_expecting_error(self, options, timeout: float = 10.0):
        emitted: list[tuple[str, object]] = []
        self.workflow = local_app.LocalWorkflow(
            options, lambda kind, payload: emitted.append((kind, payload))
        )
        env = {"FAKE_RECORD": str(self.records), "FAKE_FAIL": "1"}
        with mock.patch.dict(os.environ, env):
            self.workflow.start()
            _, seen = wait_event(
                self.workflow, "stopped", timeout=timeout, allow_errors=True
            )
        errors = [str(payload) for kind, payload in seen if kind == "error"]
        self.assertTrue(errors, f"no error event seen: {seen!r}")
        return errors[0], emitted, seen

    def stop_current(self) -> None:
        assert self.workflow is not None
        self.workflow.stop()
        self.assertTrue(self.workflow.finished.wait(timeout=8.0))

    def requests_for(self, path: str) -> list[dict[str, object]]:
        return [
            item
            for item in self.node.requests
            if urlsplit(str(item["path"])).path == path
        ]

    def install_id(self) -> str | None:
        return local_app.load_node_install(self.root / "data", self.node.base_url)

    def assert_no_secrets(self, emitted: list[tuple[str, object]]) -> None:
        secrets = ["desktop-secret", "one-time-code", self.node.session_token]
        install_id = self.install_id()
        if install_id:
            secrets.append(install_id)
        for secret in secrets:
            for _kind, payload in emitted:
                self.assertNotIn(secret, str(payload))

    def test_activation_and_import_happy_path(self):
        options = self.options()
        ready, emitted, seen = self.start_workflow(options)

        self.assertEqual(ready["publicUrl"], NODE_PUBLIC_URL)
        self.assertEqual(ready["map"]["id"], "node-map-1")
        addon = options.addon_output.read_text(encoding="utf-8")
        self.assertEqual(addon, NODE_ADDON)
        if os.name != "nt":
            self.assertEqual(stat.S_IMODE(options.addon_output.stat().st_mode), 0o600)

        statuses = [str(payload) for kind, payload in seen if kind == "status"]
        self.assertIn("Uploading map…", statuses)
        self.assertIn("Converting on the server…", statuses)

        activations = self.requests_for("/v1/activate")
        imports = self.requests_for("/v1/import")
        self.assertEqual(len(activations), 1)
        self.assertEqual(len(imports), 1)
        client_id = self.install_id()
        self.assertIsNotNone(client_id)
        self.assertGreaterEqual(len(str(client_id)), 32)
        self.assertEqual(
            json.loads(bytes(activations[0]["body"])), {"clientId": client_id}
        )
        install_file = local_app.node_installs_path(options.data_dir)
        install_entry = node_store_entry(install_file, options.node_url)
        self.assertEqual(set(install_entry), {"clientId"})
        if os.name != "nt":
            self.assertEqual(stat.S_IMODE(install_file.stat().st_mode), 0o600)
        self.assertNotIn("code", str(activations[0]["body"]))
        self.assertEqual(imports[0]["content_type"], "application/octet-stream")
        self.assertEqual(
            imports[0]["authorization"], f"Bearer {self.node.session_token}"
        )
        self.assertEqual(imports[0]["body"], self.raw_map)
        self.assertNotIn("desktop-secret", str(imports))

        session = node_store_entry(
            local_app.node_sessions_path(options.data_dir), options.node_url
        )
        self.assertEqual(set(session), {"token", "expiresAt"})
        self.assertEqual(session["token"], self.node.session_token)
        self.assert_no_secrets(emitted)
        self.assertEqual(read_records(self.records), [], "the bot should never run")
        self.stop_current()
        self.assertEqual(self.workflow.manager.snapshot(), {})

    def test_node_mode_secures_the_data_folder_without_overwriting_gitignore(self):
        options = self.options()
        ignore = options.data_dir / ".gitignore"
        ignore.parent.mkdir(parents=True, exist_ok=True)
        ignore.write_text("!*\n", encoding="utf-8")

        self.start_workflow(options)

        if os.name != "nt":
            self.assertEqual(stat.S_IMODE(options.data_dir.stat().st_mode), 0o700)
        text = ignore.read_text(encoding="utf-8")
        self.assertIn("!*", text.splitlines())
        self.assertIn("*", text.splitlines())
        self.assertIn("!.gitignore", text.splitlines())
        self.stop_current()

    def test_reconvert_workflow_preserves_existing_addon_files(self):
        fresh_addon = 'local u="map-token-abc"' "light.Brightness=l[4] light.Range=l[5]"
        stop_fake_node(self.node)
        self.node = start_fake_node(
            maps=[dict(NODE_LIST_ENTRY)],
            jobs_status=202,
            job_steps=[
                {
                    "state": "done",
                    "result": {
                        "id": "fresh-map-2",
                        "token": "fresh-map-token",
                        "addon": fresh_addon,
                        "url": NODE_PUBLIC_URL,
                    },
                }
            ],
        )
        local_app.save_node_session(
            self.root / "data",
            str(self.node.session_token),
            time.time() + 3600.0,
            str(self.node.base_url),
        )
        old_addon = self.root / "data" / "addons" / "node-scprp.lua"
        old_addon.parent.mkdir(parents=True, exist_ok=True)
        old_addon.write_text("OLD ADDON", encoding="utf-8")

        options = self.options(reconvert_source="node-map-1", addon_output=old_addon)
        emitted: list[tuple[str, object]] = []
        self.workflow = local_app.LocalWorkflow(
            options, lambda kind, payload: emitted.append((kind, payload))
        )
        with mock.patch.dict(
            os.environ, {"FAKE_RECORD": str(self.records), "FAKE_FAIL": "1"}
        ):
            self.workflow.start()
            _payload, seen = wait_event(self.workflow, "stopped", allow_errors=True)

        errors = [str(p) for k, p in seen if k == "error"]
        self.assertEqual(errors, [], seen)
        self.assertEqual(old_addon.read_text(encoding="utf-8"), "OLD ADDON")
        self.assertEqual(self.node.fresh_sources, ["node-map-1"])  # type: ignore[attr-defined]
        posts = [
            item
            for item in self.node.requests
            if urlsplit(str(item["path"])).path == "/v1/jobs"
        ]
        self.assertEqual(len(posts), 1)
        self.assertEqual(
            posts[0]["path"],
            "/v1/jobs?fresh=1&source=node-map-1&remove_text=1",
        )
        self.assertFalse(posts[0]["body"])
        self.assertEqual(self.requests_for("/v1/import"), [])
        self.assertTrue(self.requests_for("/v1/job/job-1"))
        ready = [p for k, p in emitted if k == "node_reconvert_ready"]
        self.assertEqual(len(ready), 1)
        self.assertEqual(ready[0][1], fresh_addon)

    def test_reconvert_workflow_reports_unsupported_nodes(self):
        stop_fake_node(self.node)
        self.node = start_fake_node(
            maps=[dict(NODE_LIST_ENTRY)],
            jobs_status=202,
            fresh_jobs_supported=False,
        )
        local_app.save_node_session(
            self.root / "data",
            str(self.node.session_token),
            time.time() + 3600.0,
            str(self.node.base_url),
        )
        options = self.options(reconvert_source="node-map-1")
        self.workflow = local_app.LocalWorkflow(options, lambda _k, _p: None)
        with mock.patch.dict(
            os.environ, {"FAKE_RECORD": str(self.records), "FAKE_FAIL": "1"}
        ):
            self.workflow.start()
            _payload, seen = wait_event(self.workflow, "stopped", allow_errors=True)
        errors = [str(p) for k, p in seen if k == "error"]
        self.assertEqual(len(errors), 1, seen)
        self.assertIn("does not support reconverting", errors[0])
        self.assertEqual(self.requests_for("/v1/import"), [])

    def test_remove_text_is_sent_with_the_node_import(self):
        options = self.options(remove_sign_text=True)
        self.start_workflow(options)
        imports = [
            item
            for item in self.node.requests
            if urlsplit(str(item["path"])).path == "/v1/import"
        ]
        self.assertEqual(len(imports), 1)
        self.assertEqual(
            parse_qs(urlsplit(str(imports[0]["path"])).query),
            {"remove_text": ["1"]},
        )
        self.stop_current()

    def test_session_token_is_reused_on_a_second_import(self):
        first = self.options()
        self.start_workflow(first)
        self.stop_current()
        second = self.options(
            addon_output=self.root / "data" / "addons" / "second.lua",
        )
        self.start_workflow(second)

        self.assertEqual(len(self.requests_for("/v1/activate")), 1)
        self.assertEqual(
            json.loads(bytes(self.requests_for("/v1/activate")[0]["body"])),
            {"clientId": self.install_id()},
        )
        imports = self.requests_for("/v1/import")
        self.assertEqual(len(imports), 2)
        self.assertEqual(
            imports[0]["authorization"],
            imports[1]["authorization"],
        )
        self.assertEqual(second.addon_output.read_text(encoding="utf-8"), NODE_ADDON)

    def test_expired_session_forces_fresh_activation(self):
        local_app.save_node_session(
            self.root / "data", "expired-token", time.time() - 10.0, self.node.base_url
        )
        self.start_workflow(self.options())

        activations = self.requests_for("/v1/activate")
        self.assertEqual(len(activations), 1)
        self.assertEqual(
            json.loads(bytes(activations[0]["body"])), {"clientId": self.install_id()}
        )
        imports = self.requests_for("/v1/import")
        self.assertEqual(len(imports), 1)
        self.assertEqual(
            imports[0]["authorization"], f"Bearer {self.node.session_token}"
        )
        self.assertEqual(
            node_store_entry(
                local_app.node_sessions_path(self.root / "data"), self.node.base_url
            )["token"],
            self.node.session_token,
        )

    def test_bad_activation_code_reports_a_safe_error(self):
        self.node.reject_codes = True
        error, emitted, _seen = self.start_expecting_error(
            self.options(node_code_prompt=lambda: "bad-code-999")
        )
        self.assertEqual(error, "That access code was not accepted. Request a new one.")
        for secret in ("bad-code-999", "desktop-secret"):
            self.assertNotIn(secret, error)
            for _kind, payload in emitted:
                self.assertNotIn(secret, str(payload))
        self.assertEqual(self.requests_for("/v1/import"), [])
        self.assertIsNone(
            local_app.load_node_session(self.root / "data", self.node.base_url)
        )

    def test_automatic_activation_refusal_reports_a_safe_message(self):
        self.node.reject_client_ids = True
        error, emitted, _seen = self.start_expecting_error(self.options())
        self.assertEqual(
            error,
            "Automatic activation was refused by the node. "
            "Use Settings → Upgrade access to try an access code.",
        )
        install_id = self.install_id()
        self.assertIsNotNone(install_id)
        self.assertNotIn(str(install_id), error)
        self.assert_no_secrets(emitted)
        self.assertEqual(self.requests_for("/v1/import"), [])
        self.assertIsNone(
            local_app.load_node_session(self.root / "data", self.node.base_url)
        )

    def test_unreachable_node_reports_a_fixed_safe_message(self):
        error, emitted, _seen = self.start_expecting_error(
            self.options(node_url="http://127.0.0.1:1")
        )
        self.assertEqual(
            error,
            "Could not reach the map node. Check the Node URL in Settings.",
        )
        for secret in ("one-time-code", "desktop-secret"):
            self.assertNotIn(secret, error)
            for _kind, payload in emitted:
                self.assertNotIn(secret, str(payload))
        self.assertEqual(self.requests_for("/v1/activate"), [])

    def test_cancelled_activation_stops_cleanly(self):
        emitted: list[tuple[str, object]] = []
        self.workflow = local_app.LocalWorkflow(
            self.options(node_code_prompt=lambda: None),
            lambda kind, payload: emitted.append((kind, payload)),
        )
        with mock.patch.dict(
            os.environ, {"FAKE_RECORD": str(self.records), "FAKE_FAIL": "1"}
        ):
            self.workflow.start()
            _, seen = wait_event(self.workflow, "stopped")
        statuses = [str(payload) for kind, payload in seen if kind == "status"]
        self.assertIn("Stopped.", statuses)
        self.assertFalse(any(kind == "error" for kind, _ in seen))
        self.assertEqual(self.requests_for("/v1/import"), [])
        self.assertTrue(self.workflow.finished.wait(timeout=8.0))

    def test_import_401_refreshes_the_session_once(self):
        local_app.save_node_session(
            self.root / "data",
            "old-but-valid",
            time.time() + 3600.0,
            self.node.base_url,
        )
        self.node.reject_tokens = {"old-but-valid"}

        ready, emitted, seen = self.start_workflow(self.options())
        self.assertEqual(ready["publicUrl"], NODE_PUBLIC_URL)
        activations = self.requests_for("/v1/activate")
        self.assertEqual(len(activations), 1)
        self.assertEqual(
            json.loads(bytes(activations[0]["body"])), {"clientId": self.install_id()}
        )
        imports = self.requests_for("/v1/import")
        self.assertEqual(len(imports), 2)
        self.assertEqual(imports[0]["authorization"], "Bearer old-but-valid")
        self.assertEqual(
            imports[1]["authorization"], f"Bearer {self.node.session_token}"
        )
        statuses = [str(payload) for kind, payload in seen if kind == "status"]
        self.assertIn("Node session expired; activating a new one…", statuses)
        self.assert_no_secrets(emitted)

    def test_oversize_and_rate_limited_imports_report_safe_errors(self):
        for status, expected in ((413, "100 MB"), (429, "busy")):
            with self.subTest(status=status):
                self.node.import_status = status
                install_id = local_app.ensure_node_install(
                    self.root / "data", self.node.base_url
                )
                self.node.error_body = (
                    f"boom token={self.node.session_token} id={install_id}"
                )
                error, emitted, _seen = self.start_expecting_error(self.options())
                self.assertIn(expected, error)
                self.assert_no_secrets(emitted)
                self.assertFalse(
                    (self.root / "data" / "addons" / "node-scprp.lua").exists()
                )
                self.stop_current()
                self.node.import_status = None
                self.node.error_body = None

    def test_server_error_body_is_redacted_before_emission(self):
        self.node.import_status = 500
        install_id = local_app.ensure_node_install(
            self.root / "data", self.node.base_url
        )
        self.node.error_body = (
            "failure token=" + self.node.session_token + " id=" + install_id
        )
        error, emitted, _seen = self.start_expecting_error(self.options())
        self.assertIn("failure token=[redacted] id=[redacted]", error)
        self.assert_no_secrets(emitted)


class NodeJobWorkflowTests(unittest.TestCase):
    """Job-based imports: submission, polling, progress, retry and cancel."""

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="scprp-node-job-test-")
        self.root = Path(self.temp.name)
        self.bot = self.root / "fake_bot.py"
        self.bot.write_text(FAKE_BOT, encoding="utf-8")
        self.input = self.root / "map.rbxlx"
        self.raw_map = b"<roblox>fake-place-bytes</roblox>"
        self.input.write_bytes(self.raw_map)
        self.records = self.root / "records.jsonl"
        self.workflow: local_app.LocalWorkflow | None = None
        self.node = start_fake_node(jobs_status=202)
        notifier = mock.patch.object(local_app, "desktop_notify", return_value=True)
        self.notifier = notifier.start()
        self.addCleanup(notifier.stop)

    def tearDown(self):
        if self.workflow is not None:
            self.workflow.stop()
            self.workflow.finished.wait(timeout=8.0)
            self.workflow.manager.stop_all()
        stop_fake_node(self.node)
        self.temp.cleanup()

    def options(self, **overrides) -> local_app.WorkflowOptions:
        values: dict[str, object] = dict(
            bot_command=(sys.executable, str(self.bot)),
            input_path=self.input,
            data_dir=self.root / "data",
            addon_output=self.root / "data" / "addons" / "node-scprp.lua",
            api_key="desktop-secret",
            provider=local_app.PROVIDER_NODE,
            node_url=self.node.base_url,
        )
        values.update(overrides)
        return local_app.WorkflowOptions(**values)

    def start_workflow(self, options, timeout: float = 12.0):
        emitted: list[tuple[str, object]] = []
        self.workflow = local_app.LocalWorkflow(
            options, lambda kind, payload: emitted.append((kind, payload))
        )
        with mock.patch.dict(
            os.environ, {"FAKE_RECORD": str(self.records), "FAKE_FAIL": "1"}
        ):
            self.workflow.start()
            ready, seen = wait_event(self.workflow, "ready", timeout=timeout)
        return ready, emitted, seen

    def start_expecting_error(self, options, timeout: float = 12.0):
        emitted: list[tuple[str, object]] = []
        self.workflow = local_app.LocalWorkflow(
            options, lambda kind, payload: emitted.append((kind, payload))
        )
        with mock.patch.dict(
            os.environ, {"FAKE_RECORD": str(self.records), "FAKE_FAIL": "1"}
        ):
            self.workflow.start()
            _, seen = wait_event(
                self.workflow, "stopped", timeout=timeout, allow_errors=True
            )
        errors = [str(payload) for kind, payload in seen if kind == "error"]
        self.assertTrue(errors, f"no error event seen: {seen!r}")
        return errors[0], emitted, seen

    def requests_for(self, path: str) -> list[dict[str, object]]:
        return [
            item
            for item in self.node.requests
            if urlsplit(str(item["path"])).path == path
        ]

    def stop_current(self) -> None:
        assert self.workflow is not None
        self.workflow.stop()
        self.assertTrue(self.workflow.finished.wait(timeout=8.0))

    def assert_no_secrets(self, emitted: list[tuple[str, object]]) -> None:
        secrets = [
            "desktop-secret",
            self.node.session_token,
            str(JOB_RESULT["token"]),
        ]
        install_id = local_app.load_node_install(self.root / "data", self.node.base_url)
        if install_id:
            secrets.append(install_id)
        for secret in secrets:
            for _kind, payload in emitted:
                self.assertNotIn(secret, str(payload))

    def test_job_polls_to_done_with_percent_stage_detail_and_eta(self):
        self.node.job_steps = [
            {
                "state": "running",
                "stage": "Reading the map",
                "percent": 20,
                "etaSecs": 50,
                "detail": "1/3",
            },
            {
                "state": "running",
                "stage": "Getting unions from Roblox",
                "percent": 90,
                "etaSecs": 35,
                "detail": "30/33",
                "error": "token=private-detail",
            },
            {"state": "done", "result": dict(JOB_RESULT)},
        ]
        ready, emitted, seen = self.start_workflow(self.options())

        self.assertEqual(ready["publicUrl"], NODE_PUBLIC_URL)
        self.assertEqual(ready["map"]["id"], "node-map-1")
        self.assertEqual(
            (self.root / "data" / "addons" / "node-scprp.lua").read_text(),
            NODE_ADDON,
        )
        posts = self.requests_for("/v1/jobs")
        self.assertEqual(len(posts), 1)
        self.assertEqual(posts[0]["method"], "POST")
        self.assertEqual(posts[0]["content_type"], "application/octet-stream")
        self.assertEqual(posts[0]["body"], self.raw_map)
        self.assertEqual(posts[0]["authorization"], f"Bearer {self.node.session_token}")
        polls = self.requests_for("/v1/job/job-1")
        self.assertEqual(len(polls), 3)
        self.assertTrue(all(item["method"] == "GET" for item in polls))
        self.assertEqual(self.requests_for("/v1/import"), [])
        progress = [payload for kind, payload in seen if kind == "progress"]
        self.assertEqual([item["percent"] for item in progress], [20, 90])
        self.assertEqual(progress[1]["stage"], "Getting unions from Roblox")
        self.assertEqual(progress[1]["detail"], "30/33")
        self.assertEqual(progress[1]["etaSecs"], 35)
        self.assertNotIn("private-detail", str(progress))
        self.assert_no_secrets(emitted)
        self.stop_current()

    def test_remove_text_is_sent_with_the_job_submission(self):
        self.node.job_steps = [{"state": "done", "result": dict(JOB_RESULT)}]
        ready, _emitted, _seen = self.start_workflow(
            self.options(remove_sign_text=True)
        )
        posts = [
            item
            for item in self.node.requests
            if urlsplit(str(item["path"])).path == "/v1/jobs"
        ]
        self.assertEqual(len(posts), 1)
        self.assertEqual(
            parse_qs(urlsplit(str(posts[0]["path"])).query),
            {"remove_text": ["1"]},
        )
        self.assertEqual(ready["map"]["id"], "node-map-1")
        self.stop_current()

    def test_queued_job_reports_position_and_estimated_wait(self):
        self.node.job_steps = [
            {"state": "queued", "position": 2, "percent": 0},
            {"state": "done", "result": dict(JOB_RESULT)},
        ]
        ready, emitted, seen = self.start_workflow(self.options())

        self.assertEqual(ready["publicUrl"], NODE_PUBLIC_URL)
        progress = [payload for kind, payload in seen if kind == "progress"]
        self.assertEqual(progress[0]["kind"], "queued")
        self.assertEqual(progress[0]["position"], 2)
        self.assertEqual(progress[0]["waitSecs"], 60)
        self.assert_no_secrets(emitted)
        self.stop_current()

    def test_job_busy_retries_after_retry_after_header(self):
        self.node.jobs_busy_left = 1
        self.node.jobs_retry_after = "1"
        self.node.job_steps = [{"state": "done", "result": dict(JOB_RESULT)}]
        ready, emitted, seen = self.start_workflow(self.options())

        self.assertEqual(ready["publicUrl"], NODE_PUBLIC_URL)
        self.assertEqual(len(self.requests_for("/v1/jobs")), 2)
        statuses = [str(payload) for kind, payload in seen if kind == "status"]
        self.assertIn("Node busy — retrying in 1 s", statuses)
        self.assert_no_secrets(emitted)
        self.stop_current()

    def test_job_busy_backoff_grows_with_each_retry(self):
        self.node.jobs_busy_left = 2
        self.node.jobs_retry_after = "1"
        self.node.job_steps = [{"state": "done", "result": dict(JOB_RESULT)}]
        ready, emitted, seen = self.start_workflow(self.options())

        self.assertEqual(ready["publicUrl"], NODE_PUBLIC_URL)
        statuses = [str(payload) for kind, payload in seen if kind == "status"]
        self.assertIn("Node busy — retrying in 1 s", statuses)
        self.assertIn("Node busy — retrying in 2 s", statuses)
        self.assertEqual(len(self.requests_for("/v1/jobs")), 3)
        self.assert_no_secrets(emitted)
        self.stop_current()

    def test_stop_during_job_submission_cancels_the_job(self):
        """A Stop landing while POST /v1/jobs is gated must not orphan the job."""
        gate = threading.Event()
        arrived = threading.Event()
        self.node.jobs_gate = gate
        self.node.jobs_arrived = arrived
        self.node.job_steps = [{"state": "queued", "position": 1}]
        emitted: list[tuple[str, object]] = []
        self.workflow = local_app.LocalWorkflow(
            self.options(), lambda kind, payload: emitted.append((kind, payload))
        )
        with mock.patch.dict(
            os.environ, {"FAKE_RECORD": str(self.records), "FAKE_FAIL": "1"}
        ):
            self.workflow.start()
            self.assertTrue(arrived.wait(8.0), "job submission never arrived")
            self.workflow.stop()
            gate.set()
            self.assertTrue(self.workflow.finished.wait(timeout=10.0))
            deadline = time.monotonic() + 8.0
            while time.monotonic() < deadline and not self.node.cancelled_jobs:
                time.sleep(0.02)
        self.assertEqual(self.node.cancelled_jobs, ["job-1"])
        self.assertEqual(len(self.requests_for("/v1/jobs")), 1)
        statuses = [str(payload) for kind, payload in emitted if kind == "status"]
        self.assertIn("Stopped.", statuses)
        self.assert_no_secrets(emitted)

    def test_reconvert_retries_node_busy_with_the_shared_backoff(self):
        self.node.jobs_busy_left = 1
        self.node.jobs_retry_after = "1"
        self.node.job_steps = [{"state": "done", "result": dict(JOB_RESULT)}]
        emitted: list[tuple[str, object]] = []
        self.workflow = local_app.LocalWorkflow(
            self.options(reconvert_source="node-map-1"),
            lambda kind, payload: emitted.append((kind, payload)),
        )
        with mock.patch.dict(
            os.environ, {"FAKE_RECORD": str(self.records), "FAKE_FAIL": "1"}
        ):
            self.workflow.start()
            wait_event(self.workflow, "stopped", allow_errors=True)
        posts = self.requests_for("/v1/jobs")
        self.assertEqual(len(posts), 2)
        self.assertEqual(self.node.fresh_sources, ["node-map-1", "node-map-1"])
        self.assertTrue(all("fresh=1" in post["path"] for post in posts))
        statuses = [str(payload) for kind, payload in emitted if kind == "status"]
        self.assertIn("Node busy — retrying in 1 s", statuses)
        ready = [payload for kind, payload in emitted if kind == "node_reconvert_ready"]
        self.assertEqual(len(ready), 1)
        self.assertEqual(ready[0][1], JOB_RESULT["addon"])
        self.stop_current()

    def test_job_401_refreshes_the_session_once_and_retries(self):
        local_app.save_node_session(
            self.root / "data",
            "old-but-valid",
            time.time() + 3600.0,
            self.node.base_url,
        )
        self.node.reject_tokens = {"old-but-valid"}
        self.node.job_steps = [{"state": "done", "result": dict(JOB_RESULT)}]
        ready, emitted, seen = self.start_workflow(self.options())

        self.assertEqual(ready["publicUrl"], NODE_PUBLIC_URL)
        self.assertEqual(len(self.requests_for("/v1/activate")), 1)
        posts = self.requests_for("/v1/jobs")
        self.assertEqual(
            [item["authorization"] for item in posts],
            ["Bearer old-but-valid", f"Bearer {self.node.session_token}"],
        )
        self.assertEqual(self.requests_for("/v1/import"), [])
        statuses = [str(payload) for kind, payload in seen if kind == "status"]
        self.assertIn("Node session expired; activating a new one…", statuses)
        self.assert_no_secrets(emitted)
        self.stop_current()

    def test_job_status_401_refreshes_once_and_retries_the_poll(self):
        self.node.session_token = "status-old"
        self.node.refreshed_token = "status-new"
        self.node.rotate_session_token_on_activate = True
        self.node.job_status_reject_tokens = {"status-old"}
        self.node.job_steps = [
            {"state": "running", "percent": 10, "stage": "Reading", "etaSecs": 20},
            {"state": "done", "result": dict(JOB_RESULT)},
        ]
        local_app.save_node_session(
            self.root / "data", "status-old", time.time() + 3600.0, self.node.base_url
        )
        ready, emitted, _seen = self.start_workflow(self.options())

        self.assertEqual(ready["publicUrl"], NODE_PUBLIC_URL)
        self.assertEqual(len(self.requests_for("/v1/jobs")), 1)
        polls = self.requests_for("/v1/job/job-1")
        self.assertEqual(polls[0]["authorization"], "Bearer status-old")
        self.assertTrue(
            all(item["authorization"] == "Bearer status-new" for item in polls[1:])
        )
        self.assertEqual(len(self.requests_for("/v1/activate")), 1)
        for secret in ("status-old", "status-new"):
            for _kind, payload in emitted:
                self.assertNotIn(secret, str(payload))

    def test_stop_deletes_the_running_node_job(self):
        self.node.job_steps = [
            {
                "state": "running",
                "stage": "Working",
                "percent": 10,
                "etaSecs": 100,
                "detail": "1/10",
                "delay": 2.0,
            }
        ]
        emitted: list[tuple[str, object]] = []
        self.workflow = local_app.LocalWorkflow(
            self.options(), lambda kind, payload: emitted.append((kind, payload))
        )
        self.workflow.start()
        deadline = time.monotonic() + 8.0
        while time.monotonic() < deadline and not self.requests_for("/v1/job/job-1"):
            time.sleep(0.02)
        self.assertTrue(self.requests_for("/v1/job/job-1"), "job poll never started")
        self.workflow.stop()
        self.assertTrue(self.workflow.finished.wait(timeout=8.0))

        deadline = time.monotonic() + 8.0
        while time.monotonic() < deadline and not self.node.cancelled_jobs:
            time.sleep(0.02)
        self.assertEqual(self.node.cancelled_jobs, ["job-1"])
        self.assertFalse(
            any(kind == "error" for kind, _payload in emitted),
            f"stop surfaced an error: {emitted!r}",
        )
        self.assertEqual(self.workflow.manager.snapshot(), {})

    def test_legacy_import_is_used_when_jobs_are_unsupported(self):
        for status in (404, 405):
            with self.subTest(status=status):
                stop_fake_node(self.node)
                self.node = start_fake_node(jobs_status=status)
                self.node.job_steps = [{"state": "done", "result": dict(JOB_RESULT)}]
                ready, emitted, _seen = self.start_workflow(self.options())
                self.assertEqual(ready["publicUrl"], NODE_PUBLIC_URL)
                self.assertEqual(len(self.requests_for("/v1/jobs")), 1)
                self.assertEqual(self.requests_for("/v1/job/job-1"), [])
                self.assertEqual(len(self.requests_for("/v1/import")), 1)
                self.assert_no_secrets(emitted)
                self.stop_current()

    def test_failed_job_reports_only_a_fixed_safe_message(self):
        self.node.job_steps = [
            {
                "state": "failed",
                "error": "secret token=node-map-token-xyz detail=private",
            }
        ]
        error, emitted, _seen = self.start_expecting_error(self.options())
        self.assertEqual(error, local_app.NODE_JOB_FAILED_MESSAGE)
        self.assertNotIn("private", error)
        self.assertNotIn("node-map-token-xyz", error)
        for _kind, payload in emitted:
            self.assertNotIn("private", str(payload))
        self.assertFalse((self.root / "data" / "addons" / "node-scprp.lua").exists())

    def test_failed_job_shows_the_nodes_specific_safe_reason_and_notifies(self):
        self.node.job_steps = [{"state": "failed", "error": "conversion timed out"}]
        error, emitted, _seen = self.start_expecting_error(self.options())

        self.assertEqual(error, "conversion timed out")
        self.notifier.assert_called_once()
        for _kind, payload in emitted:
            self.assertNotIn("node-session-abc", str(payload))

    def test_job_logs_are_forwarded_once_by_sequence_and_cached_is_noted(self):
        secret_line = "debug token=" + str(self.node.session_token)
        self.node.job_steps = [
            {
                "state": "running",
                "percent": 10,
                "stage": "Reading the map",
                "etaSecs": 40,
                "logs": [
                    {"seq": 1, "text": "Reading the place"},
                    {"seq": 2, "text": secret_line},
                ],
            },
            {
                "state": "running",
                "percent": 40,
                "stage": "Uploading parts",
                "etaSecs": 30,
                "logs": [
                    {"seq": 2, "text": secret_line},
                    {"seq": 3, "text": "Uploading parts"},
                ],
            },
            {
                "state": "done",
                "result": dict(JOB_RESULT),
                "cached": True,
                "logs": [{"seq": 4, "text": "Reused cached map"}],
            },
        ]
        ready, emitted, seen = self.start_workflow(self.options())

        batches = [payload for kind, payload in seen if kind == "joblog"]
        seqs = [item["seq"] for batch in batches for item in batch]
        self.assertEqual(seqs, [1, 2, 3, 4])
        self.assertNotIn(str(self.node.session_token), str(batches))
        statuses = [str(payload) for kind, payload in seen if kind == "status"]
        self.assertIn("cached — instant import", statuses)
        self.assertTrue(ready.get("cached"))
        self.notifier.assert_called_once()
        self.assert_no_secrets(emitted)
        polls = [
            item
            for item in self.node.requests
            if str(item["path"]).startswith("/v1/job/job-1")
        ]
        self.assertTrue(
            any("logCursor=" in str(item["path"]) for item in polls),
            "the client should ask for lines after its cursor",
        )


NODE_LIST_ENTRY = {
    "id": "node-map-1",
    "name": "Server Map",
    "total": 7,
    "token": "map-token-1",
    "created": "2026-11-25T12:34:56Z",
    "bytes": 2048,
}


class NodeClientTests(unittest.TestCase):
    """Headless coverage for the node's map management endpoints."""

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="scprp-node-client-test-")
        self.data_dir = Path(self.temp.name) / "data"
        self.node: ThreadingHTTPServer | None = None

    def tearDown(self):
        if self.node is not None:
            stop_fake_node(self.node)
        self.temp.cleanup()

    def start(self, **overrides) -> ThreadingHTTPServer:
        self.node = start_fake_node(**overrides)
        return self.node

    def client(self) -> local_app.NodeClient:
        assert self.node is not None
        return local_app.NodeClient(self.node.base_url, self.data_dir)

    def seed_session(self, token: str | None = None) -> None:
        assert self.node is not None
        local_app.save_node_session(
            self.data_dir,
            token or str(self.node.session_token),
            time.time() + 3600.0,
            str(self.node.base_url),
        )

    def requests_for(self, path: str) -> list[dict[str, object]]:
        assert self.node is not None
        return [
            item
            for item in self.node.requests
            if urlsplit(str(item["path"])).path == path
        ]

    def test_list_maps_reuses_the_session_and_exposes_every_field(self):
        self.start(maps=[dict(NODE_LIST_ENTRY)])
        self.seed_session()
        client = self.client()
        maps = client.list_maps()

        self.assertEqual(len(maps), 1)
        self.assertEqual(maps[0]["id"], "node-map-1")
        self.assertEqual(maps[0]["name"], "Server Map")
        self.assertEqual(maps[0]["total"], 7)
        self.assertEqual(maps[0]["token"], "map-token-1")
        self.assertEqual(maps[0]["_source"], "node")
        self.assertEqual(
            local_app.format_map_created(maps[0]["created"]), "2026-11-25 12:34"
        )
        self.assertEqual(
            client.secrets,
            (self.node.session_token,),
            "a reused token is still tracked for redaction",
        )
        requests = self.requests_for("/v1/maps")
        self.assertEqual(len(requests), 1)
        self.assertEqual(requests[0]["method"], "GET")
        self.assertEqual(
            requests[0]["authorization"], f"Bearer {self.node.session_token}"
        )
        self.assertEqual(self.requests_for("/v1/activate"), [])

    def test_get_addon_and_delete_map_use_bearer_auth(self):
        self.start(maps=[dict(NODE_LIST_ENTRY)])
        self.seed_session()
        client = self.client()

        result = client.get_addon("node-map-1")
        self.assertEqual(result["addon"], NODE_ADDON)
        self.assertEqual(result["url"], NODE_PUBLIC_URL)
        client.delete_map("node-map-1")

        self.assertEqual(self.node.deleted_maps, ["node-map-1"])  # type: ignore[union-attr]
        self.assertEqual(self.node.maps, [])  # type: ignore[union-attr]
        addon_request = self.requests_for("/v1/addon")[0]
        self.assertEqual(addon_request["method"], "GET")
        self.assertEqual(
            addon_request["path"],
            "/v1/addon?id=node-map-1&signs=1&remove_text=0",
        )
        self.assertEqual(
            addon_request["authorization"], f"Bearer {self.node.session_token}"
        )
        delete_request = self.requests_for("/v1/map/node-map-1")[0]
        self.assertEqual(delete_request["method"], "DELETE")
        self.assertEqual(
            delete_request["authorization"], f"Bearer {self.node.session_token}"
        )

    def test_get_addon_can_request_no_sign_text(self):
        self.start(maps=[dict(NODE_LIST_ENTRY)])
        self.seed_session()
        client = self.client()

        client.get_addon("node-map-1", remove_text=True)
        addon_request = self.requests_for("/v1/addon")[0]
        self.assertEqual(addon_request["path"], "/v1/addon?id=node-map-1&remove_text=1")
        self.assertEqual(
            parse_qs(urlsplit(addon_request["path"]).query)["remove_text"], ["1"]
        )

    def test_every_node_query_uses_the_deployed_signs_contract(self):
        """Pin the exact query strings for every sign-text code path."""
        self.assertEqual(local_app.remove_text_query(False), "?signs=1&remove_text=0")
        self.assertEqual(local_app.remove_text_query(True), "?remove_text=1")
        self.assertEqual(
            local_app.remove_text_query(False, "&"), "&signs=1&remove_text=0"
        )
        self.assertEqual(local_app.remove_text_query(True, "&"), "&remove_text=1")

        node = self.start(
            jobs_status=202,
            job_steps=[{"state": "done", "result": dict(JOB_RESULT)}],
        )
        self.seed_session()
        base = node.base_url
        token = str(node.session_token)
        for remove_text in (True, False):
            local_app.node_import(base, token, b"<roblox/>", (), remove_text)
            local_app.node_job_create(base, token, b"<roblox/>", (), remove_text)
            local_app.node_job_fresh(base, token, "node-map-1", (), remove_text)
            self.client().get_addon("node-map-1", remove_text)

        expected = [
            "/v1/import?remove_text=1",
            "/v1/jobs?remove_text=1",
            "/v1/jobs?fresh=1&source=node-map-1&remove_text=1",
            "/v1/addon?id=node-map-1&remove_text=1",
            "/v1/import?signs=1&remove_text=0",
            "/v1/jobs?signs=1&remove_text=0",
            "/v1/jobs?fresh=1&source=node-map-1&signs=1&remove_text=0",
            "/v1/addon?id=node-map-1&signs=1&remove_text=0",
        ]
        self.assertEqual(
            [item["path"] for item in node.requests if item["path"] in expected],
            expected,
        )

    def test_safe_map_id_accepts_expected_ids(self):
        self.assertEqual(local_app.safe_map_id(" abc123def456 "), "abc123def456")
        self.assertEqual(local_app.safe_map_id("node-map-1"), "node-map-1")

    def test_get_addon_rejects_unsafe_map_ids_before_a_request(self):
        self.start(maps=[dict(NODE_LIST_ENTRY)])
        self.seed_session()
        client = self.client()
        for bad in ("../escape", "a/b", "a b", "id?x=1", "", "x" * 129):
            with self.subTest(bad=bad), self.assertRaises(local_app.WorkflowError):
                client.get_addon(bad)
        self.assertEqual(self.requests_for("/v1/addon"), [])

    def test_same_origin_redirect_preserves_the_authorization_header(self):
        self.start(maps=[])
        self.seed_session()
        source = self.node
        assert source is not None
        source.redirects[("GET", "/v1/maps")] = (302, "/v1/maps-final")
        source.custom_responses[("GET", "/v1/maps-final")] = (
            200,
            {"maps": [dict(NODE_LIST_ENTRY)]},
            {},
        )

        maps = self.client().list_maps()

        self.assertEqual(len(maps), 1)
        final = self.requests_for("/v1/maps-final")
        self.assertEqual(len(final), 1)
        self.assertEqual(final[0]["authorization"], f"Bearer {source.session_token}")

    def test_cross_origin_activation_redirect_drops_client_id(self):
        source = self.start()
        target = start_fake_node()
        try:
            client_id = "client-id-secret-value"
            source.redirects[("POST", "/v1/activate")] = (
                307,
                f"{target.base_url}/v1/activate",
            )
            with self.assertRaises(local_app.WorkflowError) as caught:
                local_app.node_activate(
                    str(source.base_url), {"clientId": client_id}, (client_id,)
                )
            self.assertEqual(
                str(caught.exception), local_app.NODE_CROSS_ORIGIN_REDIRECT_MESSAGE
            )
            self.assertEqual(target.requests, [])
        finally:
            stop_fake_node(target)

    def test_cross_origin_redirect_drops_authorization(self):
        source = self.start()
        target = start_fake_node()
        try:
            self.seed_session()
            source.redirects[("GET", "/v1/maps")] = (
                302,
                f"{target.base_url}/v1/maps",
            )
            with self.assertRaises(local_app.WorkflowError) as caught:
                self.client().list_maps()
            self.assertEqual(
                str(caught.exception), local_app.NODE_CROSS_ORIGIN_REDIRECT_MESSAGE
            )
            self.assertEqual(target.requests, [])
        finally:
            stop_fake_node(target)

    def test_oversize_node_response_uses_a_fixed_error(self):
        with mock.patch.object(
            local_app, "MAX_NODE_RESPONSE_BYTES", 32
        ), mock.patch.object(local_app._NODE_OPENER, "open") as opened:
            response = opened.return_value.__enter__.return_value
            response.read.side_effect = lambda size: b"x" * size
            with self.assertRaises(local_app.WorkflowError) as caught:
                local_app.node_activate(
                    "https://node.example",
                    {"clientId": "secret-client-id"},
                    ("secret-client-id",),
                )
        self.assertEqual(
            str(caught.exception), local_app.NODE_RESPONSE_TOO_LARGE_MESSAGE
        )
        self.assertNotIn("secret-client-id", str(caught.exception))

    def test_oversize_error_body_uses_a_fixed_error(self):
        error = urllib.error.HTTPError(
            "https://node.example/v1/import",
            500,
            "Server Error",
            {},
            io.BytesIO(b"x" * 64),
        )
        with mock.patch.object(
            local_app, "MAX_NODE_RESPONSE_BYTES", 32
        ), mock.patch.object(local_app._NODE_OPENER, "open", side_effect=error):
            with self.assertRaises(local_app.WorkflowError) as caught:
                local_app.node_import(
                    "https://node.example", "session-token", b"map", ("session-token",)
                )
        self.assertEqual(
            str(caught.exception), local_app.NODE_RESPONSE_TOO_LARGE_MESSAGE
        )

    def test_error_detail_redacts_before_truncating(self):
        secret = "SECRET-" + "A" * 150
        detail = local_app._node_error_detail(
            ("prefix " + secret).encode("utf-8"), [secret]
        )
        self.assertLessEqual(len(detail), 200)
        self.assertIn("[redacted]", detail)
        self.assertNotIn("A" * 20, detail)

    def test_empty_node_map_list(self):
        self.start(maps=[])
        self.seed_session()
        self.assertEqual(self.client().list_maps(), [])
        self.assertEqual(len(self.requests_for("/v1/maps")), 1)

    def test_management_activation_prepares_the_private_data_dir(self):
        self.start(maps=[dict(NODE_LIST_ENTRY)])
        ignore = self.data_dir / ".gitignore"
        ignore.parent.mkdir(parents=True, exist_ok=True)
        ignore.write_text("!*\n!tokens/\n", encoding="utf-8")

        # No seeded session: managing maps activates and writes install/session.
        client = self.client()
        maps = client.list_maps()

        self.assertEqual(len(maps), 1)
        self.assertEqual(len(self.requests_for("/v1/activate")), 1)
        self.assertIsNotNone(
            local_app.load_node_session(self.data_dir, self.node.base_url)
        )
        text = ignore.read_text(encoding="utf-8")
        meaningful = [
            line.strip()
            for line in text.splitlines()
            if line.strip() and not line.strip().startswith("#")
        ]
        self.assertEqual(meaningful[-2:], ["*", "!.gitignore"])
        self.assertLess(meaningful.index("!tokens/"), len(meaningful) - 2)
        if os.name != "nt":
            self.assertEqual(stat.S_IMODE(self.data_dir.stat().st_mode), 0o700)

    def test_fresh_job_request_uses_the_deployed_query_with_no_upload(self):
        self.start(maps=[dict(NODE_LIST_ENTRY)], jobs_status=202)
        job_id = local_app.node_job_fresh(
            str(self.node.base_url),
            str(self.node.session_token),
            "node-map-1",
            (),
        )
        self.assertEqual(job_id, "job-1")
        posts = self.requests_for("/v1/jobs")
        self.assertEqual(len(posts), 1)
        self.assertEqual(
            posts[0]["path"],
            "/v1/jobs?fresh=1&source=node-map-1&signs=1&remove_text=0",
        )
        self.assertEqual(posts[0]["method"], "POST")
        self.assertFalse(posts[0]["body"])
        self.assertEqual(self.node.fresh_sources, ["node-map-1"])  # type: ignore[attr-defined]
        self.assertEqual(self.requests_for("/v1/import"), [])

    def test_fresh_job_reports_unsupported_old_nodes(self):
        self.start(
            maps=[dict(NODE_LIST_ENTRY)], jobs_status=202, fresh_jobs_supported=False
        )
        with self.assertRaises(local_app.NodeUnsupported):
            local_app.node_job_fresh(
                str(self.node.base_url),
                str(self.node.session_token),
                "node-map-1",
                (),
            )

    def test_401_refreshes_the_session_once_and_retries(self):
        self.start(maps=[dict(NODE_LIST_ENTRY)], reject_tokens={"old-but-valid"})
        self.seed_session("old-but-valid")
        client = self.client()

        maps = client.list_maps()

        self.assertEqual(len(maps), 1)
        requests = self.requests_for("/v1/maps")
        self.assertEqual(
            [item["authorization"] for item in requests],
            ["Bearer old-but-valid", f"Bearer {self.node.session_token}"],
        )
        self.assertEqual(len(self.requests_for("/v1/activate")), 1)
        self.assertEqual(
            local_app.load_node_session(self.data_dir, self.node.base_url)["token"],
            self.node.session_token,
        )
        self.assertIn(str(self.node.session_token), client.secrets)
        self.assertIn(
            str(local_app.load_node_install(self.data_dir, self.node.base_url)),
            client.secrets,
        )
        self.assertNotIn("map-token-1", str(client.secrets))

    def test_404_and_unreachable_use_fixed_safe_messages(self):
        self.start(
            session_token="leak-token-abc",
            maps_status=404,
            error_body="token=leak-token-abc client=private-id",
        )
        self.seed_session()
        with self.assertRaises(local_app.WorkflowError) as caught:
            self.client().list_maps()
        self.assertEqual(str(caught.exception), local_app.NODE_NOT_FOUND_MESSAGE)
        self.assertNotIn("leak-token-abc", str(caught.exception))
        self.assertNotIn("private-id", str(caught.exception))

        unreachable = local_app.NodeClient("http://127.0.0.1:1", self.data_dir)
        with self.assertRaises(local_app.WorkflowError) as caught:
            unreachable.list_maps()
        self.assertEqual(
            str(caught.exception),
            "Could not reach the map node. Check the Node URL in Settings.",
        )

    def test_error_details_from_the_node_are_redacted(self):
        self.start(session_token="leak-token-abc", maps_status=500)
        client_id = local_app.ensure_node_install(self.data_dir, self.node.base_url)
        self.node.error_body = "token=leak-token-abc client=" + client_id
        self.seed_session()
        client = local_app.NodeClient(self.node.base_url, self.data_dir, (client_id,))
        with self.assertRaises(local_app.WorkflowError) as caught:
            client.list_maps()
        self.assertIn("token=[redacted] client=[redacted]", str(caught.exception))
        self.assertNotIn("leak-token-abc", str(caught.exception))
        self.assertNotIn(client_id, str(caught.exception))

    def test_list_maps_keeps_conversion_counts_when_the_node_reports_them(self):
        counts = {"union_box": 2, "terrain_in_review": 3, "unknown_key": "secret"}
        self.start(maps=[dict(NODE_LIST_ENTRY, issueCounts=counts)])
        self.seed_session()
        maps = self.client().list_maps()
        self.assertEqual(maps[0]["issueCounts"], counts)
        self.assertEqual(
            local_app.conversion_quality_lines(maps[0]),
            ["Unions: 2 union boxes", "Terrain: 3 review-pending assets"],
        )
        self.assertNotIn(
            "secret", " ".join(local_app.conversion_quality_lines(maps[0]))
        )


class GuiSmokeTests(unittest.TestCase):
    def setUp(self):
        # Never probe Tk at import time: that would use the caller's DISPLAY
        # (possibly the operator's live :0) before setUpModule can isolate it.
        if _GUI_DISPLAY is None:
            self.skipTest("no private X display available")
        self.temp = tempfile.TemporaryDirectory(prefix="scprp-local-gui-test-")
        self.root = Path(self.temp.name)
        self.bot = self.root / "fake_bot.py"
        self.bot.write_text(FAKE_BOT, encoding="utf-8")
        self.input = self.root / "map.rbxlx"
        self.input.write_text("<roblox/>", encoding="utf-8")
        self.addon = self.root / "data" / "addons" / "map-scprp.lua"
        self.record = self.root / "records.jsonl"
        self.app: local_app.LocalApp | None = None
        # A GUI test must never stall the whole suite silently. If a test is
        # still running after the deadline, dump every thread's stack and exit
        # so the hang names the test instead of a runner watchdog. On expiry
        # faulthandler exits the process, so no cleanup below runs.
        self._faulthandler_timeout = _gui_stall_timeout()
        if self._faulthandler_timeout > 0:
            faulthandler.dump_traceback_later(
                self._faulthandler_timeout,
                repeat=False,
                exit=True,
                file=sys.stderr,
            )
        notifier = mock.patch.object(local_app, "desktop_notify", return_value=True)
        self.notifier = notifier.start()
        self.addCleanup(notifier.stop)

    def tearDown(self):
        if self._faulthandler_timeout > 0:
            faulthandler.cancel_dump_traceback_later()
        if self.app is not None:
            self.app.shutdown()
            self.app = None
        gc.collect()
        self.temp.cleanup()

    def test_remove_sign_text_checkbox_defaults_on_and_explains_itself(self):
        app = self.app = local_app.LocalApp(("bot",))
        self.assertTrue(app.remove_sign_text_var.get())
        self.assertEqual(app.remove_text_check.cget("text"), "Remove sign text")
        labels = [
            str(child.cget("text"))
            for child in app.remove_text_check.master.winfo_children()
            if hasattr(child, "cget")
        ]
        self.assertTrue(
            any("signs backend" in text for text in labels),
            f"no explanation next to the checkbox: {labels}",
        )
        # On is the default; unchecking is what opts back into sign text.
        app.remove_sign_text_var.set(False)
        self.assertFalse(app.remove_sign_text_var.get())

    def test_diagnostics_never_exposes_username_or_home(self):
        from pathlib import Path as _P
        import getpass

        name = _P.home().name
        sample = (
            f"Bot path: {_P.home()}/projects/scprp-map-bot/target/release/bot\n"
            f"Addon: /home/{name}/some.lua\n"
            f"user={name}\n"
        )
        cleaned = local_app.redact_diagnostics(sample, ["s3cr3t"])
        self.assertNotIn(name, cleaned)
        self.assertNotIn(str(_P.home()), cleaned)
        self.assertIn("<user>", cleaned)
        self.assertIn("~", cleaned)
        self.assertTrue(getpass.getuser() not in cleaned or len(getpass.getuser()) < 2)

    def test_dark_palette_covers_main_window_and_text_panels(self):
        app = self.app = local_app.LocalApp(("bot",))
        app.update_idletasks()
        self.assertEqual(app.cget("background"), local_app.BG)
        self.assertEqual(app.script_text.cget("background"), local_app.SURFACE)
        self.assertEqual(app.script_text.cget("foreground"), local_app.FG)
        self.assertEqual(app.log_text.cget("background"), local_app.SURFACE)
        self.assertEqual(app.log_text.cget("foreground"), local_app.FG)
        self.assertIn(local_app.DONATION_BTC_ADDRESS, local_app.DONATION_TEXT)
        app._copy_donation_address()
        self.assertEqual(app.clipboard_get(), local_app.DONATION_BTC_ADDRESS)
        app._open_settings()
        dialog = next(
            child
            for child in app.winfo_children()
            if isinstance(child, local_app.SettingsDialog)
        )
        self.assertEqual(dialog.cget("background"), local_app.BG)

    def test_new_log_lines_do_not_snap_a_scrolled_view_to_the_bottom(self):
        app = self.app = local_app.LocalApp(("bot",))
        app.update_idletasks()
        for i in range(120):
            app._append_log(f"line {i}")
        app.update_idletasks()
        app.log_text.yview_moveto(0.0)
        app.update_idletasks()
        before = app.log_text.yview()[0]
        for i in range(10):
            app._append_log(f"new {i}")
        app.update_idletasks()
        after = app.log_text.yview()[0]
        self.assertLess(abs(after - before), 0.05, (before, after))

    def test_log_follows_the_tail_when_already_at_the_bottom(self):
        app = self.app = local_app.LocalApp(("bot",))
        app.update_idletasks()
        for i in range(120):
            app._append_log(f"line {i}")
        app.update_idletasks()
        app.log_text.see("end")
        app.update_idletasks()
        app._append_log("new line")
        app.update_idletasks()
        top, bottom = app.log_text.yview()
        self.assertGreaterEqual(bottom, 0.995, (top, bottom))

    def test_drop_auto_starts_and_shows_the_script(self):
        app = self.app = local_app.LocalApp((sys.executable, str(self.bot)))
        app.settings = local_app.AppSettings(
            provider=local_app.PROVIDER_MANUAL,
            public_url="https://maps.example",
            port=8787,
            data_dir=str(self.root / "data"),
        )
        app.api_key = "desktop-secret"
        errors = []
        with mock.patch.object(
            local_app.messagebox,
            "showerror",
            side_effect=lambda title, message, **_: errors.append(message),
        ), mock.patch.dict(os.environ, {"FAKE_RECORD": str(self.record)}):
            app._on_drop(SimpleNamespace(data=app.tk.call("list", str(self.input))))
            self.assertIsNotNone(app.workflow, f"drop did not start: {errors!r}")
            self.assertEqual(app.api_key, "")
            self.assertEqual(app.drop_hint.get(), self.input.name)
            deadline = time.monotonic() + 8.0
            while time.monotonic() < deadline and not app.ready:
                app.update()
                time.sleep(0.02)
            self.assertTrue(app.ready, f"GUI did not become ready: {errors!r}")
            self.assertIn("-- generated addon", app.script_text.get("1.0", "end"))
            self.assertEqual(
                app.script_size_var.get(),
                local_app.script_size_text(app.script_text.get("1.0", "end-1c")),
            )
            self.assertIn("Test Map", app.summary_var.get())
            self.assertEqual(str(app.copy_button.cget("state")), "normal")
            self.assertEqual(str(app.save_button.cget("state")), "normal")
            app._stop()
            deadline = time.monotonic() + 8.0
            while time.monotonic() < deadline and app.workflow is not None:
                app.update()
                time.sleep(0.02)
            self.assertIsNone(app.workflow)
            self.assertEqual(errors, [])

    def test_save_script_refuses_a_git_repository(self):
        app = self.app = local_app.LocalApp(("bot",))
        (self.root / ".git").mkdir()
        destination = self.root / "map.lua"
        app.ready = True
        app.script_text.configure(state="normal")
        app.script_text.insert("1.0", "-- bearer-token-test")
        app.script_text.configure(state="disabled")
        errors = []
        with mock.patch.object(
            local_app.filedialog,
            "asksaveasfilename",
            return_value=str(destination),
        ), mock.patch.object(
            local_app.messagebox,
            "showerror",
            side_effect=lambda title, message, **_: errors.append(message),
        ):
            app._save_script()
        self.assertFalse(destination.exists())
        self.assertTrue(errors)

    def test_settings_save_keeps_secrets_in_memory_only(self):
        app = self.app = local_app.LocalApp(("bot",))
        settings_file = self.root / "settings.json"
        with mock.patch.object(local_app, "settings_path", return_value=settings_file):
            app._open_settings()
            dialog = next(
                child
                for child in app.winfo_children()
                if isinstance(child, local_app.SettingsDialog)
            )
            dialog.provider_var.set(local_app.PROVIDER_NAMED)
            dialog._update_fields()
            dialog.url_var.set("https://maps.example")
            dialog.port_var.set("8787")
            dialog.data_var.set(str(self.root / "data"))
            dialog.creator_group_var.set("123456789")
            # A local provider offers the key only after the advanced opt-in.
            dialog.advanced_key_var.set(True)
            dialog._update_fields()
            self.assertTrue(dialog.restoring_api_key())
            dialog.key_var.set("desktop-secret")
            dialog.tunnel_token_var.set("named-tunnel-secret")
            dialog._save()
            self.assertEqual(app.api_key, "desktop-secret")
            self.assertEqual(app.tunnel_token, "named-tunnel-secret")
            self.assertEqual(app.settings.provider, local_app.PROVIDER_NAMED)
            self.assertEqual(app.settings.creator_group_id, "123456789")
            saved = settings_file.read_text(encoding="utf-8")
            self.assertNotIn("desktop-secret", saved)
            self.assertNotIn("named-tunnel-secret", saved)

    def test_maps_list_finds_published_map_and_enables_actions(self):
        map_id = "abc123def456"
        data_dir = self.root / "data"
        map_dir = data_dir / "maps" / map_id
        map_dir.mkdir(parents=True)
        (map_dir / "meta.json").write_text(
            json.dumps(
                {"id": map_id, "name": "Discovered Map", "token": "live-map-token"}
            ),
            encoding="utf-8",
        )
        addons = data_dir / "addons"
        addons.mkdir(parents=True)
        script = addons / f"{map_id}-scprp.lua"
        script.write_text("-- addon for live-map-token\n", encoding="utf-8")

        settings_file = self.root / "settings.json"
        with mock.patch.object(local_app, "settings_path", return_value=settings_file):
            app = self.app = local_app.LocalApp((sys.executable, str(self.bot)))
        app.settings = local_app.AppSettings(data_dir=str(data_dir))

        deadline = time.monotonic() + 5.0
        while time.monotonic() < deadline:
            app.update()
            if any(map_id in app.maps_list.get(i) for i in range(app.maps_list.size())):
                break
            time.sleep(0.02)
        else:
            self.fail("the 200ms map refresh never populated the Maps list")

        entries = [app.maps_list.get(i) for i in range(app.maps_list.size())]
        self.assertEqual(len(entries), 1)
        self.assertIn("Discovered Map", entries[0])
        self.assertIn(map_id, entries[0])
        self.assertTrue(script.exists())

        buttons = (
            app.serve_map_button,
            app.rename_map_button,
            app.copy_addon_button,
            app.delete_map_button,
        )
        self.assertTrue(
            all(str(button.cget("state")) == "disabled" for button in buttons)
        )

        app.maps_list.selection_set(0)
        app.maps_list.event_generate("<<ListboxSelect>>")
        app.update()
        self.assertEqual(app.maps_list.curselection(), (0,))
        self.assertTrue(
            all(str(button.cget("state")) == "normal" for button in buttons)
        )

    def test_node_code_prompt_dialog_returns_code_or_cancel(self):
        app = self.app = local_app.LocalApp(("bot",))
        # The prompt refuses to wait unless a workflow is active.
        app.workflow = SimpleNamespace(stop_event=threading.Event())

        def find_widget(widget, predicate):
            for child in widget.winfo_children():
                if predicate(child):
                    return child
                found = find_widget(child, predicate)
                if found is not None:
                    return found
            return None

        def await_dialog():
            deadline = time.monotonic() + 8.0
            while time.monotonic() < deadline:
                app.update()
                for child in app.winfo_children():
                    if (
                        isinstance(child, tk.Toplevel)
                        and child.title() == "Node activation"
                    ):
                        return child
                time.sleep(0.02)
            self.fail("the activation dialog never appeared")

        def ask() -> None:
            answers.append(app._prompt_node_code())

        answers: list[str | None] = []
        thread = threading.Thread(target=ask, daemon=True)
        thread.start()
        dialog = await_dialog()
        entry = find_widget(
            dialog, lambda child: isinstance(child, local_app.ttk.Entry)
        )
        self.assertEqual(str(entry.cget("show")), "*")
        dialog.code_var.set("typed-code")
        activate = find_widget(
            dialog,
            lambda child: isinstance(child, local_app.ttk.Button)
            and str(child.cget("text")) == "Activate",
        )
        activate.invoke()
        thread.join(timeout=5.0)
        self.assertEqual(answers, ["typed-code"])
        self.assertFalse(dialog.winfo_exists())

        thread = threading.Thread(target=ask, daemon=True)
        thread.start()
        dialog = await_dialog()
        cancel = find_widget(
            dialog,
            lambda child: isinstance(child, local_app.ttk.Button)
            and str(child.cget("text")) == "Cancel",
        )
        cancel.invoke()
        thread.join(timeout=5.0)
        self.assertEqual(answers, ["typed-code", None])
        app.workflow = None

    def _open_settings_dialog(self, app):
        app._open_settings()
        return next(
            child
            for child in app.winfo_children()
            if isinstance(child, local_app.SettingsDialog)
        )

    def test_default_install_shows_no_api_key_field_and_needs_no_key(self):
        app = self.app = local_app.LocalApp(("bot",))
        settings_file = self.root / "settings.json"
        with mock.patch.object(local_app, "settings_path", return_value=settings_file):
            dialog = self._open_settings_dialog(app)
            dialog.update_idletasks()
            # The default provider is the node.
            self.assertEqual(dialog.provider_var.get(), local_app.PROVIDER_NODE)
            # The key entry, its Show toggle and the advanced opt-in are all
            # out of the layout, so a fresh install neither shows nor asks for
            # a key.
            for hidden in (
                dialog.key_entry,
                dialog.key_show,
                dialog.advanced_key_check,
            ):
                self.assertFalse(hidden.winfo_ismapped(), hidden)
            self.assertFalse(dialog.restoring_api_key())
            # Saving with no key at all is a normal, complete save.
            dialog.data_var.set(str(self.root / "data"))
            dialog.node_url_var.set("https://node.example")
            dialog._update_save_state()
            dialog._save()
        self.assertTrue(dialog._destroyed)
        self.assertEqual(app.api_key, "")
        self.assertEqual(app.settings.provider, local_app.PROVIDER_NODE)
        saved = json.loads(settings_file.read_text(encoding="utf-8"))
        self.assertEqual(saved["provider"], local_app.PROVIDER_NODE)
        self.assertNotIn("api_key", saved)

    def test_advanced_key_control_tracks_the_provider_and_its_checkbox(self):
        app = self.app = local_app.LocalApp(("bot",))
        with mock.patch.object(
            local_app, "settings_path", return_value=self.root / "settings.json"
        ):
            dialog = self._open_settings_dialog(app)
            dialog.update_idletasks()
            # Node: no advanced control at all.
            self.assertFalse(dialog.advanced_key_check.winfo_ismapped())
            self.assertFalse(dialog.key_entry.winfo_ismapped())
            # Switching to a local provider reveals the advanced control, but
            # not the key field until it is switched on.
            dialog.provider_var.set(local_app.PROVIDER_MANUAL)
            dialog._update_fields()
            dialog.update_idletasks()
            self.assertTrue(dialog.advanced_key_check.winfo_ismapped())
            self.assertFalse(dialog.key_entry.winfo_ismapped())
            self.assertFalse(dialog.key_show.winfo_ismapped())
            self.assertFalse(dialog.restoring_api_key())
            # The checkbox turns the entry and its Show toggle on, as a user's
            # click does (the checkbutton's command is what re-lays them out).
            dialog.advanced_key_check.invoke()
            dialog.update_idletasks()
            self.assertTrue(dialog.advanced_key_var.get())
            self.assertTrue(dialog.key_entry.winfo_ismapped())
            self.assertTrue(dialog.key_show.winfo_ismapped())
            self.assertTrue(dialog.restoring_api_key())
            # Turning it back off hides the key again; the field is not in use.
            dialog.advanced_key_check.invoke()
            dialog.update_idletasks()
            self.assertFalse(dialog.advanced_key_var.get())
            self.assertTrue(dialog.advanced_key_check.winfo_ismapped())
            self.assertFalse(dialog.key_entry.winfo_ismapped())
            self.assertFalse(dialog.restoring_api_key())
            # Every local provider takes the same path.
            for provider in (
                local_app.PROVIDER_CLOUDFLARE,
                local_app.PROVIDER_NAMED,
                local_app.PROVIDER_MANUAL,
            ):
                dialog.provider_var.set(provider)
                dialog._update_fields()
                dialog.update_idletasks()
                self.assertTrue(dialog.advanced_key_check.winfo_ismapped(), provider)
            dialog.destroy()

    def test_switching_back_to_node_clears_the_typed_key(self):
        app = self.app = local_app.LocalApp(("bot",))
        with mock.patch.object(
            local_app, "settings_path", return_value=self.root / "settings.json"
        ):
            dialog = self._open_settings_dialog(app)
            dialog.provider_var.set(local_app.PROVIDER_MANUAL)
            dialog._update_fields()
            dialog.advanced_key_check.invoke()
            dialog.key_var.set("desktop-secret")
            dialog.show_key_var.set(True)
            self.assertTrue(dialog.restoring_api_key())
            # Back to the node: the typed key is dropped at once, the field is
            # hidden and re-masked, and the advanced opt-in is reset.
            dialog.provider_var.set(local_app.PROVIDER_NODE)
            dialog._update_fields()
            dialog.update_idletasks()
            self.assertEqual(dialog.key_var.get(), "")
            self.assertFalse(dialog.show_key_var.get())
            self.assertFalse(dialog.advanced_key_var.get())
            self.assertEqual(str(dialog.key_entry.cget("show")), "•")
            self.assertFalse(dialog.key_entry.winfo_ismapped())
            # And a key typed anyway cannot ride into the saved settings.
            dialog.key_var.set("typed-while-hidden")
            dialog.data_var.set(str(self.root / "data"))
            dialog.node_url_var.set("https://node.example")
            dialog._update_save_state()
            dialog._save()
            self.assertFalse(dialog.winfo_exists())
        self.assertEqual(app.api_key, "")
        self.assertNotIn(
            "typed-while-hidden",
            (self.root / "settings.json").read_text(encoding="utf-8"),
        )

    def test_a_hidden_key_is_not_handed_to_a_local_converter(self):
        app = self.app = local_app.LocalApp(("bot",))
        with mock.patch.object(
            local_app, "settings_path", return_value=self.root / "settings.json"
        ):
            dialog = self._open_settings_dialog(app)
            # A local provider, advanced opt-in OFF, but a key is in the field
            # (typed, then the opt-in turned back off).
            dialog.provider_var.set(local_app.PROVIDER_MANUAL)
            dialog._update_fields()
            dialog.url_var.set("https://maps.example")
            dialog.port_var.set("8787")
            dialog.data_var.set(str(self.root / "data"))
            dialog.key_var.set("desktop-secret")
            self.assertFalse(dialog.restoring_api_key())
            dialog._save()
        self.assertEqual(app.settings.provider, local_app.PROVIDER_MANUAL)
        self.assertEqual(app.api_key, "", "a hidden key must not be applied")

    def test_settings_save_node_provider_and_url_without_secrets(self):
        app = self.app = local_app.LocalApp(("bot",))
        settings_file = self.root / "settings.json"
        # Every modal entry point is stubbed: a dialog opening inside a test
        # blocks Tk forever, so any call is both recorded and a failure.
        modals: list[tuple[str, str]] = []
        answers = {
            "showerror": True,
            "showinfo": "ok",
            "showwarning": "ok",
            "askyesno": False,
            "askokcancel": False,
            "askquestion": "no",
        }

        def record(kind: str):
            def stub(_title, message="", **_kwargs):
                modals.append((kind, str(message)))
                return answers[kind]

            return stub

        patches = [
            mock.patch.object(local_app.messagebox, kind, side_effect=record(kind))
            for kind in answers
        ]
        patches.append(
            mock.patch.object(
                local_app.simpledialog, "askstring", side_effect=record("askstring")
            )
        )
        for patcher in patches:
            patcher.start()
            self.addCleanup(patcher.stop)
        with mock.patch.object(local_app, "settings_path", return_value=settings_file):
            app._open_settings()
            dialog = next(
                child
                for child in app.winfo_children()
                if isinstance(child, local_app.SettingsDialog)
            )
            dialog.provider_var.set(local_app.PROVIDER_NODE)
            dialog._update_fields()
            self.assertEqual(str(dialog.node_url_entry.cget("state")), "normal")
            # The shipped node is already selected, so Save is live without
            # typing anything — that is the point of shipping one.
            self.assertEqual(dialog.save_hint_var.get(), "")
            self.assertEqual(str(dialog.save_button.cget("state")), "normal")
            # Default provider is the node, so no key control is offered at all.
            self.assertFalse(dialog.api_key_advanced())
            self.assertFalse(dialog.key_entry.winfo_ismapped())
            # Drive the real path a user takes to use their own node: point
            # the selected entry at a new URL, then Save.
            dialog.node_url_var.set("https://node.example")
            dialog._update_fields()
            self.assertEqual(str(dialog.save_button.cget("state")), "normal")
            self.assertEqual(dialog.save_hint_var.get(), "")
            dialog.data_var.set(str(self.root / "data"))
            # A key typed before switching provider: the advanced opt-in is the
            # only way it can reach a converter, and opting in is checked
            # against the provider in the next test. Here it must not save.
            dialog.key_var.set("desktop-secret")
            dialog.tunnel_token_var.set("named-tunnel-secret")
            self.assertFalse(dialog.restoring_api_key())
            # Press the real Save button, as a user does.
            button(dialog, "Save").invoke()
        # (a) Save adopts the typed URL as a node named "Default" and persists
        # Save adopts the typed URL as a node and persists it; it is not
        # rejected with "Keep at least one node." The name is generated
        # because the user only typed a URL.
        self.assertEqual(
            app.settings.nodes,
            [{"name": local_app.DEFAULT_NODE_NAME, "url": "https://node.example"}],
        )
        self.assertEqual(app.settings.active_node, local_app.DEFAULT_NODE_NAME)
        self.assertEqual(
            app.settings.active_node_entry()["url"], "https://node.example"
        )
        self.assertEqual(app.settings.provider, local_app.PROVIDER_NODE)
        self.assertEqual(app.settings.node_url, "https://node.example")
        # Exactly one node was created: adopting must not duplicate it.
        self.assertEqual(len(app.settings.nodes), 1)
        saved = json.loads(settings_file.read_text(encoding="utf-8"))
        self.assertEqual(
            saved["nodes"],
            [{"name": local_app.DEFAULT_NODE_NAME, "url": "https://node.example"}],
        )
        self.assertEqual(saved["active_node"], local_app.DEFAULT_NODE_NAME)
        self.assertEqual(saved["node_url"], "https://node.example")
        self.assertEqual(saved["provider"], local_app.PROVIDER_NODE)
        for secret in ("desktop-secret", "named-tunnel-secret", "one-time-code"):
            self.assertNotIn(secret, json.dumps(saved))
        # (3) No modal was opened, so nothing could have been left waiting.
        self.assertEqual(modals, [], "saving opened a modal dialog")
        self.assertFalse(dialog.winfo_exists(), "the Save dialog did not close")
        leftover_modals = [
            child
            for child in app.winfo_children()
            if isinstance(child, tk.Toplevel)
            and (
                isinstance(child, tkinter_messagebox.Message)
                or isinstance(child, tkinter_simpledialog.Dialog)
            )
        ]
        self.assertEqual(
            leftover_modals, [], "a modal message dialog was left open after saving"
        )

    def test_save_refuses_when_every_node_has_been_removed(self):
        app = self.app = local_app.LocalApp(("bot",))
        settings_file = self.root / "settings.json"
        errors: list[str] = []
        with mock.patch.object(local_app, "settings_path", return_value=settings_file):
            app._open_settings()
            dialog = next(
                child
                for child in app.winfo_children()
                if isinstance(child, local_app.SettingsDialog)
            )
            dialog.provider_var.set(local_app.PROVIDER_NODE)
            dialog.data_var.set(str(self.root / "data"))
            # The shipped node is there until the user removes it; only an
            # empty list may block Save.
            self.assertEqual(dialog.nodes, local_app.default_nodes())
            self.assertEqual(dialog._node_requirement(), "")
            dialog.node_list.selection_set(dialog.node_list.get_children()[0])
            dialog._remove_node()
            # Nothing to publish through: Save is disabled and the hint
            # explains why, so a click cannot reach _save at all.
            save = button(dialog, "Save")
            self.assertEqual(str(save.cget("state")), "disabled")
            self.assertIn("Add a node", dialog.save_hint_var.get())
            with mock.patch.object(
                local_app.messagebox,
                "showerror",
                side_effect=lambda _title, message, **_: errors.append(str(message)),
            ):
                # The programmatic path (keyboard default, tests) still gets a
                # specific message instead of the old dead-end wording.
                dialog._save()
            self.assertEqual(errors, [local_app.NO_NODE_CONFIGURED])
            self.assertTrue(dialog.winfo_exists())
            self.assertIn("Add a node", dialog.save_hint_var.get())
        self.assertFalse(settings_file.exists(), "an empty save must write nothing")

    def test_node_mode_uploads_raw_file_and_displays_the_addon(self):
        node = start_fake_node()
        self.addCleanup(stop_fake_node, node)
        app = self.app = local_app.LocalApp((sys.executable, str(self.bot)))
        app.settings = local_app.AppSettings(
            provider=local_app.PROVIDER_NODE,
            node_url=str(node.base_url),
            cloudflared_path=str(self.root / "missing-cloudflared"),
            data_dir=str(self.root / "data"),
        )
        app.api_key = "desktop-secret"
        errors = []
        dialog_titles: list[str] = []
        with mock.patch.object(
            local_app.messagebox,
            "showerror",
            side_effect=lambda title, message, **_: errors.append(message),
        ), mock.patch.dict(os.environ, {"FAKE_RECORD": str(self.record)}):
            app._on_drop(SimpleNamespace(data=app.tk.call("list", str(self.input))))
            self.assertIsNotNone(app.workflow, f"drop did not start: {errors!r}")
            self.assertEqual(str(app.settings_button.cget("state")), "disabled")
            self.assertEqual(str(app.url_button.cget("state")), "disabled")
            deadline = time.monotonic() + 10.0
            while time.monotonic() < deadline and not app.ready:
                app.update()
                dialog_titles.extend(
                    child.title()
                    for child in app.winfo_children()
                    if isinstance(child, tk.Toplevel)
                )
                time.sleep(0.02)
            self.assertTrue(app.ready, f"GUI did not become ready: {errors!r}")
            self.assertIn(NODE_ADDON, app.script_text.get("1.0", "end"))
            self.assertIn(NODE_PUBLIC_URL, app.summary_var.get())
            self.assertNotIn("desktop-secret", app.log_text.get("1.0", "end"))
            self.assertEqual(read_records(self.record), [], "the bot should never run")
            self.assertNotIn("Node activation", dialog_titles, "code prompt appeared")
            activation = [
                item for item in node.requests if item["path"] == "/v1/activate"
            ]
            self.assertEqual(len(activation), 1)
            self.assertEqual(
                json.loads(bytes(activation[0]["body"])),
                {
                    "clientId": local_app.load_node_install(
                        self.root / "data", str(node.base_url)
                    )
                },
            )
            install_file = local_app.node_installs_path(self.root / "data")
            client_id = str(
                node_store_entry(install_file, str(node.base_url))["clientId"]
            )
            self.assertNotIn(client_id, app.log_text.get("1.0", "end"))
            app._stop()
            deadline = time.monotonic() + 8.0
            while time.monotonic() < deadline and app.workflow is not None:
                app.update()
                time.sleep(0.02)
            self.assertIsNone(app.workflow)
        self.assertEqual(errors, [])

    def _fresh_node_app(self):
        settings_file = self.root / "settings.json"
        data_dir = self.root / "data"
        for name, value in (
            ("settings_path", settings_file),
            ("default_data_dir", data_dir),
        ):
            patcher = mock.patch.object(local_app, name, return_value=value)
            patcher.start()
            self.addCleanup(patcher.stop)
        app = local_app.LocalApp(("bot",))
        # The constructor schedules an implicit map refresh. Tests that need
        # maps call _refresh_maps explicitly; letting this one fire after the
        # test has changed provider/node repaints the list underneath a
        # selection and makes the map-action tests order-dependent.
        if app._maps_job is not None:
            app.after_cancel(app._maps_job)
            app._maps_job = None
        return app, settings_file, data_dir

    def _app_with_addon(self, script: str):
        """A local-mode app with a generated addon on disk, ready to display."""
        self.addon.parent.mkdir(parents=True, exist_ok=True)
        self.addon.write_text(script, encoding="utf-8")
        app = self.app = local_app.LocalApp(("bot",))
        app.settings = local_app.AppSettings(
            provider=local_app.PROVIDER_MANUAL,
            public_url="https://maps.example",
            port=8787,
            data_dir=str(self.root / "data"),
        )
        app.addon_path = self.addon
        return app

    def _ready_map(self):
        return {
            "event": "ready",
            "publicUrl": NODE_PUBLIC_URL,
            "map": {
                "name": "Test Map",
                "total": 1,
                "sourceParts": 1,
                "exportedParts": 1,
                "warnings": [],
            },
        }

    def test_script_size_label_after_ready_event(self):
        script = "-- generated addon\n" + ("é" * 512)  # 1024 UTF-8 bytes total
        app = self._app_with_addon(script)
        self.assertEqual(app.script_size_var.get(), "")
        app._show_ready(self._ready_map())
        app.update()
        self.assertEqual(app.script_size_var.get(), local_app.script_size_text(script))
        self.assertEqual(app.script_size_var.get(), "Script: 1.0 KB")
        self.assertEqual(str(app.script_size_label.cget("style")), "Muted.TLabel")

    def test_large_script_shows_passive_hint_without_blocking(self):
        script = "-- generated addon\n" + ("x" * (local_app.LARGE_SCRIPT_BYTES + 1))
        app = self._app_with_addon(script)
        app._show_ready(self._ready_map())
        app.update()
        self.assertIn(local_app.LARGE_SCRIPT_HINT, app.summary_var.get())
        self.assertEqual(
            app.summary_var.get().splitlines()[-1], local_app.LARGE_SCRIPT_HINT
        )
        self.assertEqual(app.script_size_var.get(), local_app.script_size_text(script))
        self.assertEqual(str(app.copy_button.cget("state")), "normal")
        self.assertEqual(str(app.save_button.cget("state")), "normal")

    def test_script_size_label_cleared_on_new_run(self):
        app = self._app_with_addon("-- generated addon\n" + ("y" * 2048))
        app._show_ready(self._ready_map())
        app.update()
        self.assertEqual(app.script_size_var.get(), "Script: 2.0 KB")
        app._set_running(True)
        app.update()
        self.assertEqual(app.script_size_var.get(), "")
        self.assertEqual(app.script_text.get("1.0", "end-1c"), "")

    def test_onboarding_appears_on_fresh_install_and_can_be_suppressed(self):
        app, settings_file, _data_dir = self._fresh_node_app()
        self.app = app
        dialog = wait_for_widget(
            app, lambda child: isinstance(child, local_app.OnboardingDialog)
        )
        self.assertIsNotNone(dialog, "the first-run dialog never appeared")
        labels: list[str] = []

        def collect(widget) -> None:
            for child in widget.winfo_children():
                if isinstance(child, local_app.ttk.Label):
                    labels.append(str(child.cget("text")))
                collect(child)

        collect(dialog)
        text = " ".join(labels).lower()
        # A fresh install ships with the built-in node already selected, so the
        # copy must say so and must not tell the user a node is missing.
        self.assertNotIn("no setup is needed", text)
        self.assertNotIn("project's node", text)
        self.assertNotIn("project’s node", text)
        self.assertNotIn("ships with none", text)
        self.assertIn("ships with one", text)
        self.assertIn("settings", text)
        # The user is told plainly that the node receives the place file so it
        # can be converted, so an upload is never a surprise.
        self.assertIn("receives the place file", text)
        self.assertIn("automatic", text)
        self.assertIsNone(button(dialog, "Enter access code"))
        self.assertIsNotNone(button(dialog, "OK"))
        self.assertIsNone(dialog.grab_current(), "onboarding must not grab the UI")
        check = find_widget(
            dialog,
            lambda child: isinstance(child, local_app.ttk.Checkbutton)
            and "Don't show again" in str(child.cget("text")),
        )
        self.assertIsNotNone(check)
        check.invoke()
        self.assertTrue(app.settings.hide_onboarding)
        self.assertTrue(local_app.AppSettings.load().hide_onboarding)
        saved = json.loads(settings_file.read_text(encoding="utf-8"))
        self.assertIs(saved["hide_onboarding"], True)
        dialog.destroy()
        app.update()
        self.assertIsNone(
            wait_for_widget(
                app,
                lambda child: isinstance(child, local_app.OnboardingDialog),
                timeout=0.5,
            )
        )

    def test_onboarding_is_hidden_with_a_session_or_suppression(self):
        settings_file = self.root / "settings.json"
        data_dir = self.root / "data"
        node_url = "https://node.example"
        self.assertNotEqual(node_url, local_app.DEFAULT_NODE_URL)
        local_app.save_node_session(
            data_dir, "session-secret", time.time() + 3600.0, node_url
        )
        with mock.patch.object(
            local_app, "settings_path", return_value=settings_file
        ), mock.patch.object(local_app, "default_data_dir", return_value=data_dir):
            # Seed through the patched path: a stray AppSettings.save() here
            # would write the operator's real settings file.
            local_app.AppSettings(
                nodes=[{"name": "Main", "url": node_url}],
                active_node="Main",
                data_dir=str(data_dir),
            ).save()
            app = self.app = local_app.LocalApp(("bot",))
            self.assertEqual(app.settings.active_node_url, node_url)
            self.assertIsNone(
                wait_for_widget(
                    app,
                    lambda child: isinstance(child, local_app.OnboardingDialog),
                    timeout=1.0,
                )
            )
            app.shutdown()
            self.app = None
            local_app.clear_node_session(data_dir, node_url)
            # Seeded from the loaded settings, not a bare AppSettings(): the
            # bare default carries the built-in node and would save that URL
            # over "Main".
            seeded = local_app.AppSettings.load()
            seeded.nodes = [{"name": "Main", "url": node_url}]
            seeded.active_node = "Main"
            seeded.data_dir = str(data_dir)
            seeded.hide_onboarding = True
            seeded.save()
            self.assertEqual(seeded.active_node_url, node_url)
            second = self.app = local_app.LocalApp(("bot",))
            self.assertEqual(second.settings.active_node_url, node_url)

    def test_settings_upgrade_access_posts_a_code_without_leaking_it(self):
        node = start_fake_node()
        self.addCleanup(stop_fake_node, node)
        app, _settings_file, data_dir = self._fresh_node_app()
        self.app = app
        app.settings.node_url = str(node.base_url)
        errors = []
        with mock.patch.object(
            local_app.messagebox,
            "showerror",
            side_effect=lambda title, message, **_: errors.append(message),
        ):
            app._open_settings()
            settings_dialog = next(
                child
                for child in app.winfo_children()
                if isinstance(child, local_app.SettingsDialog)
            )
            upgrade = button(settings_dialog, "Upgrade access")
            self.assertIsNotNone(upgrade)
            self.assertEqual(str(upgrade.cget("state")), "normal")
            upgrade.invoke()
            self.assertFalse(settings_dialog.winfo_exists())
            prompt = wait_for_widget(
                app,
                lambda child: isinstance(child, tk.Toplevel)
                and child.title() == "Node activation",
            )
            self.assertIsNotNone(prompt)
            prompt.code_var.set("one-time-code")
            button(prompt, "Activate").invoke()
            deadline = time.monotonic() + 8.0
            while time.monotonic() < deadline:
                app.update()
                if (
                    local_app.load_node_session(data_dir, str(node.base_url))
                    is not None
                ):
                    break
                time.sleep(0.02)
            session = local_app.load_node_session(data_dir, str(node.base_url))
            self.assertIsNotNone(session, f"no session saved: {errors!r}")
            self.assertEqual(session["token"], node.session_token)
            self.assertEqual(errors, [])
            activation = [
                item for item in node.requests if item["path"] == "/v1/activate"
            ]
            self.assertEqual(len(activation), 1)
            self.assertEqual(
                json.loads(bytes(activation[0]["body"])), {"code": "one-time-code"}
            )
            session_entry = node_store_entry(
                local_app.node_sessions_path(data_dir), str(node.base_url)
            )
            session_file = json.dumps(session_entry)
            log = app.log_text.get("1.0", "end")
            self.assertIsNone(local_app.load_node_install(data_dir, str(node.base_url)))
            self.assertNotIn("one-time-code", session_file)
            for secret in ("one-time-code", node.session_token):
                self.assertNotIn(secret, log)

    def test_first_import_activates_automatically_with_no_dialog_or_code(self):
        node = start_fake_node()
        self.addCleanup(stop_fake_node, node)
        app, _settings_file, data_dir = self._fresh_node_app()
        self.app = app
        app.settings.node_url = str(node.base_url)
        errors = []
        dialog_titles: list[str] = []
        with mock.patch.object(
            local_app.messagebox,
            "showerror",
            side_effect=lambda title, message, **_: errors.append(message),
        ), mock.patch.dict(os.environ, {"FAKE_RECORD": str(self.record)}):
            # The informational onboarding dialog is open and must not block imports.
            onboarding = wait_for_widget(
                app, lambda child: isinstance(child, local_app.OnboardingDialog)
            )
            self.assertIsNotNone(onboarding)
            app._on_drop(SimpleNamespace(data=app.tk.call("list", str(self.input))))
            self.assertIsNotNone(app.workflow, f"drop did not start: {errors!r}")
            deadline = time.monotonic() + 10.0
            while time.monotonic() < deadline and not app.ready:
                app.update()
                dialog_titles.extend(
                    child.title()
                    for child in app.winfo_children()
                    if isinstance(child, tk.Toplevel)
                )
                time.sleep(0.02)
            self.assertTrue(app.ready, f"GUI did not become ready: {errors!r}")
            self.assertNotIn("Node activation", dialog_titles)
            activation = [
                item for item in node.requests if item["path"] == "/v1/activate"
            ]
            self.assertEqual(len(activation), 1)
            client_id = local_app.load_node_install(data_dir, str(node.base_url))
            self.assertIsNotNone(client_id)
            self.assertEqual(
                json.loads(bytes(activation[0]["body"])), {"clientId": client_id}
            )
            session = local_app.load_node_session(data_dir, str(node.base_url))
            self.assertIsNotNone(session)
            self.assertEqual(session["token"], node.session_token)
            self.assertEqual(errors, [])
            log = app.log_text.get("1.0", "end")
            self.assertNotIn(str(client_id), log)
            self.assertNotIn(node.session_token, log)

    def _node_maps_app(self, node, *, seed_session: bool = True):
        app, _settings_file, data_dir = self._fresh_node_app()
        self.app = app
        app.settings.hide_onboarding = True
        app.settings.provider = local_app.PROVIDER_NODE
        app.settings.node_url = str(node.base_url)
        if seed_session:
            local_app.save_node_session(
                data_dir,
                str(node.session_token),
                time.time() + 3600.0,
                str(node.base_url),
            )
        return app, data_dir

    def _wait_for_entry(self, app, text: str, timeout: float = 8.0):
        deadline = time.monotonic() + timeout
        entries: list[str] = []
        while time.monotonic() < deadline:
            app.update()
            entries = [app.maps_list.get(i) for i in range(app.maps_list.size())]
            if any(text in entry for entry in entries):
                return entries
            time.sleep(0.02)
        self.fail(f"the Maps list never showed {text!r}: {entries!r}")

    def _wait_for_status(self, app, fragment: str, timeout: float = 8.0) -> None:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            app.update()
            if fragment in app.status_var.get():
                return
            time.sleep(0.02)
        self.fail(f"status never showed {fragment!r}: {app.status_var.get()!r}")

    def _select_first_map(self, app) -> None:
        # A queued map refresh can repaint the listbox between selection and
        # the assertion; reselect once if that happens.
        for _ in range(2):
            app.maps_list.selection_clear(0, "end")
            app.maps_list.selection_set(0)
            app.maps_list.event_generate("<<ListboxSelect>>")
            app.update()
            if app.maps_list.curselection():
                return
        self.assertEqual(app.maps_list.curselection(), (0,))

    def _entries(self, app) -> list[str]:
        return [app.maps_list.get(i) for i in range(app.maps_list.size())]

    def _pump(self, app, seconds: float = 0.6) -> None:
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            app.update()
            time.sleep(0.01)

    def _gated_maps_node(self, maps):
        """A node whose list replies wait on a gate the test controls."""
        gate = threading.Event()
        arrived = threading.Event()
        node = start_fake_node(maps=list(maps), maps_gate=gate, maps_arrived=arrived)
        self.addCleanup(stop_fake_node, node)
        return node, gate, arrived

    def _two_node_app(self, first, second):
        """An app using ``first`` with both nodes' private state prepared."""
        app, _settings_file, data_dir = self._fresh_node_app()
        self.app = app
        app.settings.hide_onboarding = True
        app.settings.provider = local_app.PROVIDER_NODE
        app.settings.nodes = [
            {"name": "First", "url": str(first.base_url)},
            {"name": "Second", "url": str(second.base_url)},
        ]
        app.settings.active_node = "First"
        local_app.save_node_session(
            data_dir,
            str(first.session_token),
            time.time() + 3600.0,
            str(first.base_url),
        )
        local_app.ensure_node_install(data_dir, str(second.base_url))
        app.apply_settings(app.settings, "", "")
        app.update()  # runs the scheduled _refresh_maps -> gated request
        return app, data_dir

    def _switch_node(self, app, name: str) -> None:
        app.node_selector_var.set(name)
        app.node_combo.event_generate("<<ComboboxSelected>>")
        app.update()

    def _assert_map_actions_disabled(self, app) -> None:
        for control in (
            app.serve_map_button,
            app.rename_map_button,
            app.copy_addon_button,
            app.delete_map_button,
            app.reconvert_button,
        ):
            self.assertEqual(str(control.cget("state")), "disabled")

    def test_stale_node_maps_reply_does_not_overwrite_the_current_node(self):
        first, gate, arrived = self._gated_maps_node(
            [{**NODE_LIST_ENTRY, "id": "a-map", "name": "Stale A Map"}]
        )
        second = start_fake_node(
            maps=[{**NODE_LIST_ENTRY, "id": "b-map", "name": "Current B Map"}]
        )
        self.addCleanup(stop_fake_node, second)
        app, _data_dir = self._two_node_app(first, second)
        self.assertTrue(arrived.wait(5.0), "the first maps request never arrived")

        self._switch_node(app, "Second")
        self._wait_for_entry(app, "Current B Map")

        gate.set()  # the slow reply for the old node arrives last
        deadline = time.monotonic() + 5.0
        while time.monotonic() < deadline and first.maps_replied < 1:
            time.sleep(0.01)
        self._pump(app)
        joined = " ".join(self._entries(app))
        self.assertIn("Current B Map", joined)
        self.assertNotIn("Stale A Map", joined)
        self.assertEqual(app.settings.active_node, "Second")
        self.assertEqual(app.settings.active_node_url, str(second.base_url))

    def test_switch_back_to_first_node_eventually_shows_its_maps(self):
        first, gate, arrived = self._gated_maps_node(
            [{**NODE_LIST_ENTRY, "id": "a-stale", "name": "Stale A Map"}]
        )
        second = start_fake_node(
            maps=[{**NODE_LIST_ENTRY, "id": "b-map", "name": "B Map"}]
        )
        self.addCleanup(stop_fake_node, second)
        app, _data_dir = self._two_node_app(first, second)
        self.assertTrue(arrived.wait(5.0))

        self._switch_node(app, "Second")
        self._wait_for_entry(app, "B Map")

        # The blocked request keeps its old snapshot; the switch back starts a
        # fresh request whose newer snapshot is the one that must be shown.
        first.maps = [{**NODE_LIST_ENTRY, "id": "a-current", "name": "Current A Map"}]
        arrived.clear()
        self._switch_node(app, "First")
        self.assertTrue(
            arrived.wait(5.0),
            "switching back must start a new request while the old one is in flight",
        )
        requests = [
            item for item in first.requests if urlsplit(item["path"]).path == "/v1/maps"
        ]
        self.assertGreaterEqual(len(requests), 2)

        gate.set()
        deadline = time.monotonic() + 5.0
        while time.monotonic() < deadline and first.maps_replied < 2:
            time.sleep(0.01)
        self._wait_for_entry(app, "Current A Map")
        self._pump(app)
        joined = " ".join(self._entries(app))
        self.assertIn("Current A Map", joined)
        self.assertNotIn("Stale A Map", joined)
        self.assertNotIn("B Map", joined)
        self.assertEqual(app.settings.active_node, "First")

    def test_failed_maps_refresh_keeps_an_explicit_state_and_disables_selection(self):
        node = start_fake_node(maps_status=404, error_body="token=leak-token-abc")
        self.addCleanup(stop_fake_node, node)
        app, _data_dir = self._node_maps_app(node)

        app._refresh_maps()
        self._wait_for_status(app, local_app.NODE_NOT_FOUND_MESSAGE)
        self.assertEqual(app._maps_state, "unknown")
        self.assertTrue(any("unknown" in entry for entry in self._entries(app)))
        self.assertEqual(app._maps_cache, [])
        app.maps_list.selection_set(0)
        app.maps_list.event_generate("<<ListboxSelect>>")
        app.update()
        self._assert_map_actions_disabled(app)

        node.maps_status = None
        node.maps = [dict(NODE_LIST_ENTRY)]
        app._refresh_maps()
        self._wait_for_entry(app, "Server Map")
        self.assertEqual(app._maps_state, "ready")

        node.maps_status = 404
        app._refresh_maps()
        self._wait_for_status(app, local_app.NODE_NOT_FOUND_MESSAGE)
        self.assertEqual(app._maps_state, "stale")
        self.assertTrue(any("stale" in entry for entry in self._entries(app)))
        self.assertEqual(app._maps_cache, [])
        app.maps_list.selection_set(0)
        app.maps_list.event_generate("<<ListboxSelect>>")
        app.update()
        self._assert_map_actions_disabled(app)

    def test_switching_to_local_provider_ignores_in_flight_node_results(self):
        node, gate, arrived = self._gated_maps_node(
            [{**NODE_LIST_ENTRY, "id": "node-only", "name": "Node Only Map"}]
        )
        data_dir = self.root / "data"
        local_map = data_dir / "maps" / "local-1"
        local_map.mkdir(parents=True, exist_ok=True)
        (local_map / "meta.json").write_text(
            json.dumps({"id": "local-1", "name": "Local Only Map"}), encoding="utf-8"
        )
        app, _data_dir = self._node_maps_app(node)
        app._refresh_maps()
        self.assertTrue(arrived.wait(5.0))

        app.apply_settings(
            local_app.AppSettings(
                provider=local_app.PROVIDER_MANUAL,
                public_url="https://maps.example",
                port=8787,
                data_dir=str(data_dir),
            ),
            "",
            "",
        )
        app.update()
        entries = self._wait_for_entry(app, "Local Only Map")
        self.assertFalse(any("Node Only Map" in entry for entry in entries))

        gate.set()
        deadline = time.monotonic() + 5.0
        while time.monotonic() < deadline and node.maps_replied < 1:
            time.sleep(0.01)
        self._pump(app)
        joined = " ".join(self._entries(app))
        self.assertIn("Local Only Map", joined)
        self.assertNotIn("Node Only Map", joined)
        self.assertEqual(app.settings.provider, local_app.PROVIDER_MANUAL)
        self.assertEqual(app._maps_state, "ready")

    def test_maps_tab_lists_node_maps_without_exposing_tokens(self):
        node = start_fake_node(maps=[dict(NODE_LIST_ENTRY)])
        self.addCleanup(stop_fake_node, node)
        app, _data_dir = self._node_maps_app(node)
        app._refresh_maps()

        entries = self._wait_for_entry(app, "Server Map")
        joined = " ".join(entries)
        self.assertIn("node-map-1", joined)
        self.assertIn("2026-11-25 12:34", joined)
        self.assertNotIn("map-token-1", joined)
        self.assertNotIn("token:", joined)
        self.assertIn("7 parts", joined)
        requests = [item for item in node.requests if item["path"] == "/v1/maps"]
        self.assertEqual(len(requests), 1)
        self.assertEqual(requests[0]["method"], "GET")
        self.assertEqual(requests[0]["authorization"], f"Bearer {node.session_token}")
        log = app.log_text.get("1.0", "end")
        self.assertNotIn(str(node.session_token), log)
        self.assertNotIn("map-token-1", log)

    def test_node_maps_empty_list_shows_a_safe_empty_state(self):
        node = start_fake_node(maps=[])
        self.addCleanup(stop_fake_node, node)
        app, _data_dir = self._node_maps_app(node)
        app._refresh_maps()

        entries = self._wait_for_entry(app, "No maps on the node yet.")
        self.assertEqual(len(entries), 1)
        self.assertIn("Loaded 0 map(s)", app.status_var.get())

    def test_node_maps_refresh_the_session_once_after_a_401(self):
        node = start_fake_node(
            maps=[dict(NODE_LIST_ENTRY)], reject_tokens={"old-but-valid"}
        )
        self.addCleanup(stop_fake_node, node)
        app, data_dir = self._node_maps_app(node, seed_session=False)
        local_app.save_node_session(
            data_dir, "old-but-valid", time.time() + 3600.0, str(node.base_url)
        )
        app._refresh_maps()

        self._wait_for_entry(app, "Server Map")
        requests = [item for item in node.requests if item["path"] == "/v1/maps"]
        self.assertEqual(
            [item["authorization"] for item in requests],
            ["Bearer old-but-valid", f"Bearer {node.session_token}"],
        )
        self.assertEqual(
            len([item for item in node.requests if item["path"] == "/v1/activate"]),
            1,
        )
        log = app.log_text.get("1.0", "end")
        for secret in ("old-but-valid", str(node.session_token), "map-token-1"):
            self.assertNotIn(secret, log)

    def test_node_maps_404_and_unreachable_use_fixed_safe_messages(self):
        node = start_fake_node(
            session_token="leak-token-abc",
            maps_status=404,
            error_body="token=leak-token-abc client=private-id",
        )
        self.addCleanup(stop_fake_node, node)
        app, data_dir = self._node_maps_app(node)
        app._refresh_maps()
        self._wait_for_status(app, local_app.NODE_NOT_FOUND_MESSAGE)
        log = app.log_text.get("1.0", "end")
        for secret in ("leak-token-abc", "private-id"):
            self.assertNotIn(secret, log)

        app.settings.node_url = "http://127.0.0.1:1"
        local_app.save_node_session(
            data_dir, "old-but-valid", time.time() + 3600.0, "http://127.0.0.1:1"
        )
        app._refresh_maps()
        self._wait_for_status(app, "Could not reach the map node.")
        entries = [app.maps_list.get(i) for i in range(app.maps_list.size())]
        self.assertTrue(
            any(
                "Map list stale" in entry or "Map list unknown" in entry
                for entry in entries
            ),
            entries,
        )
        self.assertIn(app._maps_state, {"stale", "unknown"})
        self.assertEqual(app._maps_cache, [])

    def test_node_serve_fetches_the_addon_and_emits_ready(self):
        node = start_fake_node(maps=[dict(NODE_LIST_ENTRY)])
        self.addCleanup(stop_fake_node, node)
        app, data_dir = self._node_maps_app(node)
        app._refresh_maps()
        self._wait_for_entry(app, "Server Map")
        self._select_first_map(app)

        app.serve_map_button.invoke()
        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline and not app.ready:
            app.update()
            time.sleep(0.02)
        self.assertTrue(
            app.ready, f"serve never became ready: {app.status_var.get()!r}"
        )

        self.assertIn(NODE_ADDON, app.script_text.get("1.0", "end"))
        self.assertEqual(
            app.script_size_var.get(), local_app.script_size_text(NODE_ADDON)
        )
        self.assertEqual(app.public_url, NODE_PUBLIC_URL)
        addon_path = data_dir / "addons" / "node-map-1-scprp.lua"
        self.assertEqual(addon_path.read_text(encoding="utf-8"), NODE_ADDON)
        if os.name != "nt":
            self.assertEqual(stat.S_IMODE(addon_path.stat().st_mode), 0o600)
        requests = [
            item
            for item in node.requests
            if urlsplit(item["path"]).path == "/v1/addon"
            and "id=node-map-1" in item["path"]
        ]
        self.assertEqual(len(requests), 1)
        self.assertEqual(requests[0]["method"], "GET")
        self.assertEqual(requests[0]["authorization"], f"Bearer {node.session_token}")
        self.assertEqual(read_records(self.record), [], "no local server or tunnel ran")
        log = app.log_text.get("1.0", "end")
        self.assertNotIn(str(node.session_token), log)
        self.assertNotIn("map-token-1", log)

    def test_node_copy_addon_uses_the_node_endpoint(self):
        node = start_fake_node(maps=[dict(NODE_LIST_ENTRY)])
        self.addCleanup(stop_fake_node, node)
        app, _data_dir = self._node_maps_app(node)
        app._refresh_maps()
        self._wait_for_entry(app, "Server Map")
        self._select_first_map(app)

        self.assertFalse(hasattr(app, "copy_token_button"))
        app.copy_addon_button.invoke()
        deadline = time.monotonic() + 8.0
        while time.monotonic() < deadline:
            app.update()
            try:
                if app.clipboard_get() == NODE_ADDON:
                    break
            except tk.TclError:
                pass
            time.sleep(0.02)
        self.assertEqual(app.clipboard_get(), NODE_ADDON)
        requests = [
            item
            for item in node.requests
            if urlsplit(item["path"]).path == "/v1/addon"
            and "id=node-map-1" in item["path"]
        ]
        self.assertEqual(len(requests), 1)
        self.assertEqual(requests[0]["authorization"], f"Bearer {node.session_token}")

    def test_node_delete_calls_the_node_and_refreshes_the_list(self):
        node = start_fake_node(maps=[dict(NODE_LIST_ENTRY)])
        self.addCleanup(stop_fake_node, node)
        app, _data_dir = self._node_maps_app(node)
        app._refresh_maps()
        self._wait_for_entry(app, "Server Map")
        self._select_first_map(app)

        prompts: list[tuple[str, str]] = []

        def confirm(title, message, **_kwargs):
            prompts.append((title, message))
            return True

        with mock.patch.object(local_app.messagebox, "askyesno", side_effect=confirm):
            app.delete_map_button.invoke()

        deadline = time.monotonic() + 8.0
        while time.monotonic() < deadline and not node.deleted_maps:
            app.update()
            time.sleep(0.02)
        self.assertEqual(node.deleted_maps, ["node-map-1"])
        requests = [item for item in node.requests if item["method"] == "DELETE"]
        self.assertEqual(len(requests), 1)
        self.assertEqual(requests[0]["path"], "/v1/map/node-map-1")
        self.assertEqual(requests[0]["authorization"], f"Bearer {node.session_token}")
        self.assertEqual(prompts[0][0], "Delete map")
        self.assertIn("Server Map", prompts[0][1])
        self.assertNotIn("map-token-1", prompts[0][1])
        self._wait_for_entry(app, "No maps on the node yet.")

    def _wait_for_var(self, app, variable, text: str, timeout: float = 12.0) -> None:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            app.update()
            if text in variable.get():
                return
            time.sleep(0.02)
        self.fail(f"{variable.get()!r} never contained {text!r}")

    def _wait_for_ready(self, app, timeout: float = 12.0) -> None:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            app.update()
            if app.ready:
                return
            time.sleep(0.02)
        self.fail(f"GUI never became ready: {app.status_var.get()!r}")

    def _job_app(self, node):
        app = self.app = local_app.LocalApp((sys.executable, str(self.bot)))
        app.settings = local_app.AppSettings(
            provider=local_app.PROVIDER_NODE,
            node_url=str(node.base_url),
            data_dir=str(self.root / "data"),
            hide_onboarding=True,
        )
        return app

    def test_node_job_progress_shows_percent_stage_detail_and_eta(self):
        node = start_fake_node(jobs_status=202)
        node.job_steps = [
            {
                "state": "running",
                "stage": "Getting unions from Roblox",
                "percent": 90,
                "etaSecs": 35,
                "detail": "30/33",
                "delay": 2.0,
            },
            {"state": "done", "result": dict(JOB_RESULT)},
        ]
        self.addCleanup(stop_fake_node, node)
        app = self._job_app(node)
        errors = []
        with mock.patch.object(
            local_app.messagebox,
            "showerror",
            side_effect=lambda title, message, **_: errors.append(message),
        ), mock.patch.dict(os.environ, {"FAKE_RECORD": str(self.record)}):
            app._on_drop(SimpleNamespace(data=app.tk.call("list", str(self.input))))
            self.assertIsNotNone(app.workflow, f"drop did not start: {errors!r}")
            self._wait_for_var(app, app.summary_var, "30/33")
            self.assertEqual(str(app.progress["mode"]), "determinate")
            self.assertEqual(int(app.progress["value"]), 90)
            self.assertEqual(app.node_percent_var.get(), "90%")
            status = app.status_var.get()
            self.assertIn("%", status)
            self.assertIn("min", status)
            self.assertIn("Getting unions from Roblox", status)
            self.assertIn("30/33", status)
            self.assertIn("about 1 min left", app.summary_var.get())

            self._wait_for_ready(app)
            self.assertEqual(str(app.progress["mode"]), "indeterminate")
            self.assertEqual(app.node_percent_var.get(), "")
            self.assertIn(NODE_ADDON, app.script_text.get("1.0", "end"))
            self.assertEqual(app.public_url, NODE_PUBLIC_URL)
        self.assertEqual(errors, [])

    def test_node_job_queued_position_and_estimated_wait(self):
        node = start_fake_node(jobs_status=202)
        node.job_steps = [
            {"state": "queued", "position": 2, "delay": 2.0},
            {"state": "done", "result": dict(JOB_RESULT)},
        ]
        self.addCleanup(stop_fake_node, node)
        app = self._job_app(node)
        with mock.patch.dict(os.environ, {"FAKE_RECORD": str(self.record)}):
            app._on_drop(SimpleNamespace(data=app.tk.call("list", str(self.input))))
            self._wait_for_var(app, app.status_var, "Queued — position 2 · about 1 min")
            self.assertIn("min", app.status_var.get())
            self.assertIn("about 1 min", app.summary_var.get())
            self.assertEqual(str(app.progress["mode"]), "determinate")
            self.assertEqual(int(app.progress["value"]), 0)
            self.assertEqual(app.node_percent_var.get(), "Queued")
            self._wait_for_ready(app)
        self.assertFalse(
            any(item["path"] == "/v1/import" for item in node.requests),
            "job mode must not use the legacy import",
        )

    def test_node_job_stop_button_cancels_the_running_job(self):
        node = start_fake_node(jobs_status=202)
        node.job_steps = [
            {
                "state": "running",
                "stage": "Working",
                "percent": 10,
                "etaSecs": 100,
                "detail": "1/10",
                "delay": 2.0,
            }
        ]
        self.addCleanup(stop_fake_node, node)
        app = self._job_app(node)
        with mock.patch.dict(os.environ, {"FAKE_RECORD": str(self.record)}):
            app._on_drop(SimpleNamespace(data=app.tk.call("list", str(self.input))))
            deadline = time.monotonic() + 10.0
            while time.monotonic() < deadline:
                app.update()
                if any(item["path"] == "/v1/job/job-1" for item in node.requests):
                    break
                time.sleep(0.02)
            else:
                self.fail("the node job was never polled")

            app.stop_button.invoke()
            deadline = time.monotonic() + 10.0
            while time.monotonic() < deadline and not node.cancelled_jobs:
                app.update()
                time.sleep(0.02)
            self.assertEqual(node.cancelled_jobs, ["job-1"])
            deadline = time.monotonic() + 10.0
            while time.monotonic() < deadline and app.workflow is not None:
                app.update()
                time.sleep(0.02)
            self.assertIsNone(app.workflow)
            self.assertNotIn("Error", app.log_text.get("1.0", "end"))

    def test_ready_event_restores_indeterminate_progress(self):
        app = self.app = local_app.LocalApp(("bot",))
        app.progress.configure(mode="determinate", value=50)
        app.node_percent_var.set("50%")
        app._show_ready({"event": "ready", "publicUrl": NODE_PUBLIC_URL})
        app.update()
        self.assertEqual(str(app.progress["mode"]), "indeterminate")
        self.assertEqual(app.node_percent_var.get(), "")

    def test_node_job_failure_shows_the_specific_safe_reason(self):
        node = start_fake_node(jobs_status=202)
        node.job_steps = [{"state": "failed", "error": "Roblox asset upload failed"}]
        self.addCleanup(stop_fake_node, node)
        app = self._job_app(node)
        errors: list[str] = []
        with mock.patch.object(
            local_app.messagebox,
            "showerror",
            side_effect=lambda title, message, **_: errors.append(message),
        ), mock.patch.dict(os.environ, {"FAKE_RECORD": str(self.record)}):
            app._on_drop(SimpleNamespace(data=app.tk.call("list", str(self.input))))
            deadline = time.monotonic() + 12.0
            while time.monotonic() < deadline and not errors:
                app.update()
                time.sleep(0.02)
        self.assertTrue(
            any("Roblox asset upload failed" in message for message in errors),
            f"the specific reason was not shown: {errors!r}",
        )
        self.notifier.assert_called()

    def test_node_job_logs_are_appended_once_and_cached_note_is_shown(self):
        node = start_fake_node(jobs_status=202)
        node.job_steps = [
            {
                "state": "running",
                "percent": 10,
                "stage": "Reading the map",
                "etaSecs": 40,
                "delay": 1.5,
                "logs": [
                    {"seq": 1, "text": "Reading the place"},
                    {"seq": 2, "text": "debug token=" + str(node.session_token)},
                ],
            },
            {
                "state": "done",
                "result": dict(JOB_RESULT),
                "cached": True,
                "logs": [
                    {"seq": 2, "text": "debug token=" + str(node.session_token)},
                    {"seq": 3, "text": "Reused cached map"},
                ],
            },
        ]
        self.addCleanup(stop_fake_node, node)
        app = self._job_app(node)
        with mock.patch.dict(os.environ, {"FAKE_RECORD": str(self.record)}):
            app._on_drop(SimpleNamespace(data=app.tk.call("list", str(self.input))))
            self._wait_for_ready(app)
        log = app.log_text.get("1.0", "end")
        self.assertEqual(log.count("Reading the place"), 1)
        self.assertEqual(log.count("Reused cached map"), 1)
        self.assertNotIn(str(node.session_token), log)
        self.assertIn("cached — instant import", app.summary_var.get())
        self.notifier.assert_called()

    def test_node_selector_is_shown_only_in_node_mode(self):
        app = self.app = local_app.LocalApp(("bot",))
        app.apply_settings(
            local_app.AppSettings(data_dir=str(self.root / "data")), "", ""
        )
        app.update_idletasks()
        # A fresh install ships with the default node, so node mode has exactly
        # one choice and the selector shows it rather than being empty.
        self.assertEqual(app.settings.nodes, local_app.default_nodes())
        self.assertEqual(
            tuple(app.node_combo.cget("values")), (local_app.DEFAULT_NODE_NAME,)
        )
        self.assertEqual(app.node_selector_var.get(), local_app.DEFAULT_NODE_NAME)
        self.assertTrue(app.node_combo.winfo_ismapped())

        app.apply_settings(
            local_app.AppSettings(
                provider=local_app.PROVIDER_MANUAL,
                public_url="https://maps.example",
                port=8787,
                data_dir=str(self.root / "data"),
            ),
            "",
            "",
        )
        app.update_idletasks()
        self.assertFalse(app.node_combo.winfo_ismapped())

        app.apply_settings(
            local_app.AppSettings(
                nodes=[
                    {"name": "Main", "url": "http://127.0.0.1:9101"},
                    {"name": "Backup", "url": "https://backup.example"},
                ],
                active_node="Backup",
                node_url="https://backup.example",
                data_dir=str(self.root / "data"),
            ),
            "",
            "",
        )
        app.update_idletasks()
        self.assertTrue(app.node_combo.winfo_ismapped())
        self.assertEqual(tuple(app.node_combo.cget("values")), ("Main", "Backup"))
        self.assertEqual(app.node_selector_var.get(), "Backup")

    def test_settings_dialog_adds_removes_and_validates_nodes(self):
        app = self.app = local_app.LocalApp(("bot",))
        settings_file = self.root / "settings.json"
        errors: list[str] = []
        with mock.patch.object(local_app, "settings_path", return_value=settings_file):
            app._open_settings()
            dialog = next(
                child
                for child in app.winfo_children()
                if isinstance(child, local_app.SettingsDialog)
            )
            with mock.patch.object(
                local_app.messagebox,
                "showerror",
                side_effect=lambda _title, message, **_: errors.append(message),
            ):
                # A fresh install opens the dialog with the shipped node
                # already in the list and selected, so Save is live at once.
                self.assertEqual(dialog.nodes, local_app.default_nodes())
                self.assertEqual(dialog.active_node_name, local_app.DEFAULT_NODE_NAME)
                self.assertEqual(str(dialog.save_button.cget("state")), "normal")
                # Clear it: the shipped node is removable, and with no node
                # left Save must refuse rather than publish nowhere.
                dialog.node_list.selection_set(dialog.node_list.get_children()[0])
                dialog._remove_node()
                self.assertEqual(str(dialog.save_button.cget("state")), "disabled")
                self.assertIn("Add a node", dialog.save_hint_var.get())
                errors.clear()
                button(dialog, "Add").invoke()
                # An empty Add is refused with a specific message and adds
                # nothing: the node list stays empty, not merely falsy.
                self.assertEqual(errors, ["Enter a name and URL for the node."])
                self.assertEqual(dialog.nodes, [])
                self.assertEqual(dialog.active_node_name, "")
                errors.clear()

                dialog.node_name_var.set("Second")
                dialog.node_url_var.set("http://127.0.0.1:9191/")
                button(dialog, "Add").invoke()
                self.assertEqual(
                    dialog.nodes, [{"name": "Second", "url": "http://127.0.0.1:9191"}]
                )
                self.assertEqual(dialog.active_node_name, "Second")
                self.assertEqual(str(dialog.save_button.cget("state")), "normal")
                self.assertEqual(dialog.save_hint_var.get(), "")

                dialog.node_name_var.set("SECOND")
                dialog.node_url_var.set("https://third.example")
                button(dialog, "Add").invoke()
                self.assertTrue(errors, "duplicate names must be refused")
                errors.clear()

                dialog.node_name_var.set("Third")
                dialog.node_url_var.set("http://127.0.0.1:9191/")
                button(dialog, "Add").invoke()
                self.assertTrue(errors, "duplicate URLs must be refused")
                errors.clear()

                dialog.node_name_var.set("Third")
                dialog.node_url_var.set("http://public.example")
                button(dialog, "Add").invoke()
                self.assertTrue(errors, "invalid URLs must be refused")
                errors.clear()

                dialog.node_list.selection_set("Second")
                dialog._on_node_pick()
                dialog.node_name_var.set("Renamed")
                button(dialog, "Apply").invoke()
                self.assertEqual([node["name"] for node in dialog.nodes], ["Renamed"])
                self.assertEqual(dialog.active_node_name, "Renamed")

                dialog.node_list.selection_set("Renamed")
                dialog._on_node_pick()
                button(dialog, "Remove").invoke()
                # Removing the only node is allowed: the app then has none and
                # asks for one before publishing.
                self.assertEqual(dialog.nodes, [])
                self.assertEqual(dialog.active_node_name, "")
                self.assertEqual(dialog.node_name_var.get(), "")
                self.assertEqual(dialog.node_url_var.get(), "")
                button(dialog, "Remove").invoke()
                self.assertTrue(errors, "remove with no selection must be refused")
                errors.clear()

                dialog.node_name_var.set("Backup")
                dialog.node_url_var.set("https://backup.example")
                button(dialog, "Add").invoke()

            dialog.data_var.set(str(self.root / "data"))
            dialog.key_var.set("desktop-secret")
            dialog._save()
        saved = json.loads(settings_file.read_text(encoding="utf-8"))
        self.assertEqual(
            saved["nodes"],
            [{"name": "Backup", "url": "https://backup.example"}],
        )
        self.assertNotIn("Default", settings_file.read_text(encoding="utf-8"))
        self.assertEqual(saved["active_node"], "Backup")
        self.assertNotIn("desktop-secret", settings_file.read_text(encoding="utf-8"))

    def test_switching_node_uses_its_url_for_activation_maps_and_jobs(self):
        first = start_fake_node()
        second = start_fake_node(jobs_status=202, maps=[dict(NODE_LIST_ENTRY)])
        second.job_steps = [{"state": "done", "result": dict(JOB_RESULT)}]
        self.addCleanup(stop_fake_node, first)
        self.addCleanup(stop_fake_node, second)
        app, _settings_file, data_dir = self._fresh_node_app()
        self.app = app
        app.settings.hide_onboarding = True
        app.settings.nodes = [
            {"name": "First", "url": str(first.base_url)},
            {"name": "Second", "url": str(second.base_url)},
        ]
        local_app.save_node_session(
            data_dir,
            str(first.session_token),
            time.time() + 3600.0,
            str(first.base_url),
        )
        local_app.ensure_node_install(data_dir, str(second.base_url))
        app.apply_settings(app.settings, "", "")
        # The constructor's one-shot 200 ms maps refresh and the after(0)
        # refresh queued by apply_settings are still outstanding here. Drain
        # both against "First" before switching: if either fires afterwards
        # it starts another refresh for "Second" while that node's first
        # activation is still in flight, so the node sees two activations.
        if app._maps_job is not None:
            app.after_cancel(app._maps_job)
            app._maps_job = None
        app.update()
        deadline = time.monotonic() + 8.0
        while time.monotonic() < deadline and not any(
            item["path"] == "/v1/maps" for item in first.requests
        ):
            app.update()
            time.sleep(0.02)
        first_maps_before = len(
            [item for item in first.requests if item["path"] == "/v1/maps"]
        )

        app.node_selector_var.set("Second")
        app.node_combo.event_generate("<<ComboboxSelected>>")
        app.update()
        self.assertEqual(app.settings.active_node, "Second")
        self.assertEqual(app.settings.active_node_url, str(second.base_url))
        self.assertEqual(local_app.AppSettings.load().active_node, "Second")

        # _on_node_selected already started "Second"'s maps refresh. Adding
        # another one here would activate the node twice before its session
        # has been saved.
        self._wait_for_entry(app, "Server Map")
        self.assertEqual(
            len([i for i in second.requests if i["path"] == "/v1/activate"]), 1
        )
        self.assertEqual(
            len([i for i in first.requests if i["path"] == "/v1/maps"]),
            first_maps_before,
        )

        with mock.patch.dict(os.environ, {"FAKE_RECORD": str(self.record)}):
            app._on_drop(SimpleNamespace(data=app.tk.call("list", str(self.input))))
            self._wait_for_ready(app)
        self.assertTrue(
            [i for i in second.requests if urlsplit(i["path"]).path == "/v1/jobs"]
        )
        self.assertEqual(
            [i for i in first.requests if i["path"] in {"/v1/jobs", "/v1/import"}], []
        )

    def test_copy_selection_never_discloses_map_tokens(self):
        node = start_fake_node(maps=[dict(NODE_LIST_ENTRY)])
        self.addCleanup(stop_fake_node, node)
        app, _data_dir = self._node_maps_app(node)
        app._refresh_maps()
        self._wait_for_entry(app, "Server Map")
        self._select_first_map(app)

        app._copy_maps_selection()
        text = app.clipboard_get()
        self.assertIn("node-map-1", text)
        self.assertIn("Server Map", text)
        self.assertNotIn("map-token-1", text)
        self.assertNotIn(str(node.session_token), text)

    def test_copy_selection_redacts_node_secrets_echoed_in_names(self):
        node = start_fake_node(maps=[dict(NODE_LIST_ENTRY)])
        self.addCleanup(stop_fake_node, node)
        app, _data_dir = self._node_maps_app(node)
        echoed = "echoed-session-token"
        app._show_maps(
            [
                {
                    "id": "node-map-1",
                    "name": f"Map {echoed}",
                    "token": "map-token-1",
                    "_source": "node",
                }
            ]
        )
        app._track_node_secrets([echoed])
        self._select_first_map(app)

        app._copy_maps_selection()
        text = app.clipboard_get()
        self.assertIn("node-map-1", text)
        self.assertNotIn(echoed, text)

    def test_copy_selection_redacts_map_token_but_addon_keeps_it(self):
        node = start_fake_node(maps=[dict(NODE_LIST_ENTRY)])
        self.addCleanup(stop_fake_node, node)
        app, _data_dir = self._node_maps_app(node)
        token = "map-token-1"
        app._show_maps(
            [
                {
                    "id": "node-map-1",
                    "name": f"Map {token}",
                    "token": token,
                    "_source": "node",
                }
            ]
        )
        self._select_first_map(app)

        app._copy_maps_selection()
        details = app.clipboard_get()
        self.assertIn("node-map-1", details)
        self.assertNotIn(token, details)
        self.assertIn("redacted", app.status_var.get())

        # Exported addons are not map details: the credential stays intact.
        addon = f'local u="{token}"'
        app.ready = True
        app._set_script_text(addon)
        app._copy_script()
        self.assertEqual(app.clipboard_get(), addon)
        self.assertIn(token, app.clipboard_get())

    def test_rename_is_local_and_survives_a_restart(self):
        node = start_fake_node(maps=[dict(NODE_LIST_ENTRY)])
        self.addCleanup(stop_fake_node, node)
        app, _data_dir = self._node_maps_app(node)
        app._refresh_maps()
        self._wait_for_entry(app, "Server Map")
        self._select_first_map(app)

        with mock.patch.object(
            local_app.simpledialog, "askstring", return_value="Kitchen Map"
        ):
            app.rename_map_button.invoke()
        app.update()
        key = app._alias_scope_key("node-map-1")
        self.assertEqual(app.settings.map_aliases[key], "Kitchen Map")
        self.assertIn("Kitchen Map", app.maps_list.get(0))
        self.assertNotIn("map-token-1", app.maps_list.get(0))
        self.assertIn("Map renamed to", app.status_var.get())

        # A fresh app loads the alias back from settings.json.
        app.shutdown()
        self.app = None
        second, _data_dir = self._node_maps_app(node)
        second._refresh_maps()
        entries = self._wait_for_entry(second, "Kitchen Map")
        self.assertTrue(any("Kitchen Map" in entry for entry in entries))
        self.assertFalse(any("map-token-1" in entry for entry in entries))

    def test_alias_is_isolated_by_node_and_provider(self):
        node = start_fake_node(maps=[dict(NODE_LIST_ENTRY)])
        self.addCleanup(stop_fake_node, node)
        app, _data_dir = self._node_maps_app(node)
        app._refresh_maps()
        self._wait_for_entry(app, "Server Map")
        self._select_first_map(app)
        with mock.patch.object(
            local_app.simpledialog, "askstring", return_value="Only Here"
        ):
            app.rename_map_button.invoke()

        key = local_app.map_alias_key(
            local_app.PROVIDER_NODE,
            local_app.node_key(str(node.base_url)),
            "node-map-1",
        )
        self.assertEqual(app.settings.map_aliases[key], "Only Here")

        entry = {
            "id": "node-map-1",
            "name": "Server Map",
            "_source": "node",
            "token": "map-token-1",
        }
        # The same map id from a different node must not inherit the alias.
        app.settings.nodes = [
            dict(app.settings.nodes[0]),
            {"name": "Other", "url": "https://other-node.example"},
        ]
        app.settings.active_node = "Other"
        app._show_maps([dict(entry)])
        shown = app.maps_list.get(0)
        self.assertIn("Server Map", shown)
        self.assertNotIn("Only Here", shown)
        self.assertNotIn("map-token-1", shown)

        # Local mode must not inherit a node alias either, and a local map can
        # be renamed without touching its id or token.
        app.settings.provider = local_app.PROVIDER_MANUAL
        app.settings.active_node = app.settings.nodes[0]["name"]
        local_entry = {
            "id": "local-1",
            "name": "Local Map",
            "_source": "local",
            "token": "local-token",
        }
        app._show_maps([local_entry])
        self._select_first_map(app)
        with mock.patch.object(
            local_app.simpledialog, "askstring", return_value="My Local Map"
        ):
            app.rename_map_button.invoke()
        local_key = local_app.map_alias_key(local_app.PROVIDER_MANUAL, "", "local-1")
        self.assertEqual(app.settings.map_aliases[local_key], "My Local Map")
        self.assertIn("My Local Map", app.maps_list.get(0))
        self.assertEqual(app._maps_cache[0]["id"], "local-1")
        self.assertEqual(app._maps_cache[0]["token"], "local-token")

    def test_rename_handles_blank_invalid_cancelled_and_failed_names(self):
        node = start_fake_node(maps=[dict(NODE_LIST_ENTRY)])
        self.addCleanup(stop_fake_node, node)
        app, _data_dir = self._node_maps_app(node)
        app._refresh_maps()
        self._wait_for_entry(app, "Server Map")
        self._select_first_map(app)
        key = app._alias_scope_key("node-map-1")

        with mock.patch.object(
            local_app.simpledialog, "askstring", return_value="bad\nname"
        ), mock.patch.object(local_app.messagebox, "showerror") as error:
            app.rename_map_button.invoke()
        self.assertTrue(error.called)
        self.assertNotIn(key, app.settings.map_aliases)

        with mock.patch.object(local_app.simpledialog, "askstring", return_value=None):
            app.rename_map_button.invoke()
        self.assertNotIn(key, app.settings.map_aliases)

        with mock.patch.object(
            local_app.simpledialog, "askstring", return_value="First Name"
        ):
            app.rename_map_button.invoke()
        self.assertEqual(app.settings.map_aliases[key], "First Name")
        self._select_first_map(app)

        with mock.patch.object(
            local_app.simpledialog, "askstring", return_value="Second Name"
        ), mock.patch.object(
            app.settings, "save", side_effect=OSError("read-only")
        ), mock.patch.object(
            local_app.messagebox, "showerror"
        ) as error:
            app.rename_map_button.invoke()
        self.assertTrue(error.called)
        self.assertEqual(app.settings.map_aliases[key], "First Name")
        self.assertIn("Could not save", app.status_var.get())

        with mock.patch.object(local_app.simpledialog, "askstring", return_value="   "):
            app.rename_map_button.invoke()
        self.assertNotIn(key, app.settings.map_aliases)
        self.assertIn("Server Map", app.maps_list.get(0))
        self.assertNotIn("First Name", app.maps_list.get(0))

    def test_export_uses_original_light_values_and_has_no_brightness_control(self):
        app = self.app = local_app.LocalApp(("bot",))
        app.ready = True
        # Two lights with distinct converted brightness/range values. Export
        # must pass them through unchanged: no selector, no global multiplier.
        script = (
            'local u="map-token-abc"'
            'local SIGNS={{"Stop","sign text"}} '
            "light(1.25, 12) light(7.75, 3.5)\n"
        )
        app._set_script_text(script)
        labels = [
            str(child.cget("text"))
            for child in app.remove_text_check.master.winfo_children()
            if hasattr(child, "cget")
        ]
        self.assertFalse(
            any("brightness" in text.lower() for text in labels),
            f"the removed brightness selector is still in the UI: {labels}",
        )
        self.assertFalse(hasattr(app, "light_scale_var"))
        copied, note = app._export_script()
        self.assertEqual(copied, script)
        self.assertIsNone(note)
        self.assertNotIn("LIGHT_SCALE", copied)
        app._copy_script()
        self.assertEqual(app.clipboard_get(), script)

    def test_reconvert_button_is_for_node_maps_only(self):
        app = self.app = local_app.LocalApp(("bot",))
        app.settings = local_app.AppSettings(provider=local_app.PROVIDER_MANUAL)
        app._show_maps([{"id": "local-1", "name": "Local Map", "_source": "local"}])
        self._select_first_map(app)
        app.reconvert_button.invoke()
        if "node maps only" not in app.status_var.get():
            # A queued maps refresh can clear the selection between the
            # helper's click and this invoke; retry against a live selection.
            self._select_first_map(app)
            app.reconvert_button.invoke()
        self._wait_for_status(app, "node maps only")
        self.assertIsNone(app.workflow)

    def test_reconvert_as_new_preserves_old_files_and_exposes_new_addon(self):
        fresh_addon = 'local u="fresh-token"' "light.Brightness=l[4] light.Range=l[5]"
        node = start_fake_node(
            maps=[dict(NODE_LIST_ENTRY)],
            jobs_status=202,
            job_steps=[
                {
                    "state": "done",
                    "result": {
                        "id": "fresh-map-2",
                        "token": "fresh-map-token",
                        "addon": fresh_addon,
                        "url": NODE_PUBLIC_URL,
                    },
                }
            ],
        )
        self.addCleanup(stop_fake_node, node)
        app, data_dir = self._node_maps_app(node)
        old = data_dir / "addons" / "node-map-1-scprp.lua"
        old.parent.mkdir(parents=True, exist_ok=True)
        old.write_text("OLD ADDON", encoding="utf-8")

        app._show_maps([dict(NODE_LIST_ENTRY, _source="node")])
        self._select_first_map(app)
        self.assertEqual(str(app.reconvert_button.cget("state")), "normal")
        app._reconvert_selected_map()
        deadline = time.monotonic() + 8.0
        while time.monotonic() < deadline and not app.reconvert_addon:
            app.update()
            time.sleep(0.02)
        self.assertTrue(app.reconvert_addon, "reconvert result was not shown")
        while time.monotonic() < deadline and app.workflow is not None:
            app.update()
            time.sleep(0.02)
        self.assertIsNone(app.workflow)

        self.assertEqual(old.read_text(encoding="utf-8"), "OLD ADDON")
        self.assertIn("Reconverted as a new map", app.log_text.get("1.0", "end"))
        self.assertEqual(app.reconvert_addon, fresh_addon)
        self.assertIsNone(app.addon_path)
        self.assertEqual(node.fresh_sources, ["node-map-1"])  # type: ignore[attr-defined]
        posts = [
            item
            for item in node.requests
            if urlsplit(str(item["path"])).path == "/v1/jobs"
        ]
        self.assertEqual(len(posts), 1)
        self.assertEqual(
            posts[0]["path"],
            "/v1/jobs?fresh=1&source=node-map-1&remove_text=1",
        )
        self.assertFalse(posts[0]["body"])
        self.assertEqual(
            [i for i in node.requests if urlsplit(str(i["path"])).path == "/v1/import"],
            [],
        )

        # Still exportable after the workflow stops, without touching files.
        self.assertEqual(str(app.copy_button.cget("state")), "normal")
        app._copy_script()
        self.assertEqual(app.clipboard_get(), fresh_addon)

    def test_reconvert_success_identifies_new_id_and_selects_it_after_refresh(self):
        fresh_addon = 'local u="fresh-token"'
        fresh_entry = {
            **NODE_LIST_ENTRY,
            "id": "fresh-map-2",
            "name": "Fresh Map",
            "token": "fresh-map-token",
        }
        node = start_fake_node(
            maps=[dict(NODE_LIST_ENTRY)],
            jobs_status=202,
            job_steps=[
                {"state": "queued", "position": 1},
                {
                    "state": "done",
                    "result": {
                        "id": "fresh-map-2",
                        "token": "fresh-map-token",
                        "addon": fresh_addon,
                        "url": NODE_PUBLIC_URL,
                    },
                },
            ],
        )
        self.addCleanup(stop_fake_node, node)
        app, _data_dir = self._node_maps_app(node)
        app._show_maps([dict(NODE_LIST_ENTRY, _source="node")])
        self._select_first_map(app)
        # Hold every list reply from here on so the ready status is observed
        # before any refresh can repaint it to "Loaded N map(s)". Arm the gate
        # before the reconvert starts, or an early refresh slips through.
        gate = threading.Event()
        arrived = threading.Event()
        node.maps_gate = gate
        node.maps_arrived = arrived
        app._reconvert_selected_map()
        # The node publishes the fresh map while the reconvert job is running.
        node.maps = [dict(NODE_LIST_ENTRY), dict(fresh_entry)]

        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline and not app.reconvert_addon:
            app.update()
            time.sleep(0.02)
        self.assertTrue(app.reconvert_addon, "reconvert result was not shown")
        self.assertEqual(app.reconvert_map_id, "fresh-map-2")
        # Read the message before the refresh reply is released.
        self.assertIn("fresh-map-2", app.status_var.get())
        self.assertIn("fresh-map-2", app.log_text.get("1.0", "end"))

        # The success refresh is asynchronous: wait for the node to answer it,
        # then assert the new map is listed and selected -- not the old map.
        self.assertTrue(
            arrived.wait(timeout=10.0), "the post-reconvert list refresh never started"
        )
        gate.set()
        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline and node.maps_replied < 1:
            app.update()
            time.sleep(0.02)
        self.assertEqual(node.maps_replied, 1, "the refresh reply was never consumed")
        self._wait_for_entry(app, "Fresh Map")
        deadline = time.monotonic() + 5.0
        while time.monotonic() < deadline:
            app.update()
            selected = app.maps_list.curselection()
            if len(selected) == 1 and "fresh-map-2" in app.maps_list.get(selected[0]):
                break
            time.sleep(0.02)
        selected = app.maps_list.curselection()
        self.assertEqual(len(selected), 1, "exactly one map must be selected")
        self.assertIn("fresh-map-2", app.maps_list.get(selected[0]))
        self.assertEqual(str(app.copy_addon_button.cget("state")), "normal")

    def test_reconvert_copy_addon_uses_new_map_not_the_old_selection(self):
        fresh_addon = 'local u="fresh-token"'
        node = start_fake_node(
            maps=[dict(NODE_LIST_ENTRY)],
            jobs_status=202,
            job_steps=[
                {
                    "state": "done",
                    "result": {
                        "id": "fresh-map-2",
                        "token": "fresh-map-token",
                        "addon": fresh_addon,
                        "url": NODE_PUBLIC_URL,
                    },
                }
            ],
        )
        self.addCleanup(stop_fake_node, node)
        app, _data_dir = self._node_maps_app(node)
        app._show_maps([dict(NODE_LIST_ENTRY, _source="node")])
        self._select_first_map(app)
        app._reconvert_selected_map()

        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline and not app.reconvert_addon:
            app.update()
            time.sleep(0.02)
        self.assertTrue(app.reconvert_addon)
        while time.monotonic() < deadline and app.workflow is not None:
            app.update()
            time.sleep(0.02)
        self.assertIsNone(app.workflow)

        # Simulate the stale state the report describes: the old source map is
        # still selected and the node has not listed the new map yet.
        self._wait_for_entry(app, "Server Map")
        self.assertEqual(app._maps_state, "ready")
        app.maps_list.selection_clear(0, "end")
        app.maps_list.selection_set(0)
        app.maps_list.event_generate("<<ListboxSelect>>")
        app.update()
        self.assertEqual(app.maps_list.curselection(), (0,))
        self.assertIn("node-map-1", app.maps_list.get(0))
        self.assertEqual(str(app.copy_addon_button.cget("state")), "normal")

        app.copy_addon_button.invoke()
        self.assertEqual(app.clipboard_get(), fresh_addon)
        self.assertIn("fresh-map-2", app.status_var.get())
        addon_requests = [
            item
            for item in node.requests
            if urlsplit(str(item["path"])).path == "/v1/addon"
        ]
        self.assertEqual(addon_requests, [], "Copy addon fetched the old map")

    def test_copy_addon_for_unrelated_map_ignores_reconvert_result(self):
        stale_addon = 'local u="fresh-token"'
        node = start_fake_node(
            maps=[
                dict(NODE_LIST_ENTRY),
                {**NODE_LIST_ENTRY, "id": "other-map", "name": "Other Map"},
            ],
            addon_map_id="other-map",
            addon_script="OTHER MAP ADDON",
        )
        self.addCleanup(stop_fake_node, node)
        app, _data_dir = self._node_maps_app(node)
        app._show_maps(
            [
                dict(NODE_LIST_ENTRY, _source="node"),
                {
                    **NODE_LIST_ENTRY,
                    "id": "other-map",
                    "name": "Other Map",
                    "_source": "node",
                },
            ]
        )

        # Simulate a completed reconvert of node-map-1 whose result is still
        # held in memory waiting to be exported.
        app.reconvert_addon = stale_addon
        app.reconvert_map_id = "fresh-map-2"
        app.reconvert_source_map_id = "node-map-1"
        app.reconvert_scope = app._map_scope()

        other = next(
            index
            for index in range(app.maps_list.size())
            if "other-map" in app.maps_list.get(index)
        )
        app.maps_list.selection_clear(0, "end")
        app.maps_list.selection_set(other)
        app.maps_list.event_generate("<<ListboxSelect>>")
        app.update()
        self.assertEqual(app._selected_map()["id"], "other-map")

        app.copy_addon_button.invoke()
        deadline = time.monotonic() + 8.0
        while time.monotonic() < deadline:
            app.update()
            try:
                if app.clipboard_get() == "OTHER MAP ADDON":
                    break
            except tk.TclError:
                pass
            time.sleep(0.02)
        self.assertEqual(app.clipboard_get(), "OTHER MAP ADDON")
        self.assertNotIn(stale_addon, app.clipboard_get())
        requests = [
            item
            for item in node.requests
            if urlsplit(str(item["path"])).path == "/v1/addon"
            and "id=other-map" in item["path"]
        ]
        self.assertEqual(len(requests), 1)

    def test_serving_node_map_discards_reconvert_result(self):
        stale_addon = 'local u="fresh-token"'
        node = start_fake_node(
            maps=[dict(NODE_LIST_ENTRY)], addon_script="SERVED ADDON"
        )
        self.addCleanup(stop_fake_node, node)
        app, _data_dir = self._node_maps_app(node)
        app._show_maps([dict(NODE_LIST_ENTRY, _source="node")])
        self._select_first_map(app)

        app.reconvert_addon = stale_addon
        app.reconvert_map_id = "fresh-map-2"
        app.reconvert_source_map_id = "node-map-1"
        app.reconvert_scope = app._map_scope()
        app._set_script_text(stale_addon)

        app.serve_map_button.invoke()
        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline and not app.ready:
            app.update()
            time.sleep(0.02)
        self.assertTrue(
            app.ready, f"serve never became ready: {app.status_var.get()!r}"
        )

        # The served map's addon is what is shown and copied, not the old
        # reconvert result that happened to still be in memory.
        self.assertIn("SERVED ADDON", app.script_text.get("1.0", "end"))
        self.assertEqual(app.reconvert_addon, "")
        self.assertEqual(app.reconvert_map_id, "")
        self.assertEqual(app.reconvert_source_map_id, "")
        app._copy_script()
        self.assertEqual(app.clipboard_get(), "SERVED ADDON")

    def test_node_switch_with_colliding_id_discards_reconvert_addon(self):
        stale_addon = 'local u="old-token"'
        first = start_fake_node(
            maps=[dict(NODE_LIST_ENTRY)], addon_script="FIRST NODE ADDON"
        )
        self.addCleanup(stop_fake_node, first)
        second = start_fake_node(
            maps=[{**NODE_LIST_ENTRY, "name": "Colliding Map"}],
            addon_script="SECOND NODE ADDON",
            addon_map_id="node-map-1",
        )
        self.addCleanup(stop_fake_node, second)
        app, data_dir = self._node_maps_app(first)
        app._show_maps([dict(NODE_LIST_ENTRY, _source="node")])
        self._select_first_map(app)
        app.reconvert_addon = stale_addon
        app.reconvert_map_id = "fresh-map-2"
        app.reconvert_source_map_id = "node-map-1"
        source_scope = app._map_scope()
        app.reconvert_scope = source_scope

        local_app.save_node_session(
            data_dir,
            str(second.session_token),
            time.time() + 3600.0,
            str(second.base_url),
        )
        app.settings.nodes = [
            {"name": "First", "url": str(first.base_url)},
            {"name": "Second", "url": str(second.base_url)},
        ]
        app.settings.active_node = "First"
        app._update_node_selector()
        app.node_selector_var.set("Second")
        app._on_node_selected()

        self.assertEqual(app.reconvert_addon, "")
        self.assertIsNone(app.reconvert_scope)
        self.assertIn("reconvert result discarded", app.status_var.get())

        self._wait_for_entry(app, "Colliding Map")
        index = next(
            i
            for i in range(app.maps_list.size())
            if "Colliding Map" in app.maps_list.get(i)
        )
        app.maps_list.selection_clear(0, "end")
        app.maps_list.selection_set(index)
        app.maps_list.event_generate("<<ListboxSelect>>")
        app.update()
        self.assertEqual(app._selected_map()["id"], "node-map-1")
        app.copy_addon_button.invoke()
        deadline = time.monotonic() + 8.0
        while time.monotonic() < deadline:
            app.update()
            try:
                if app.clipboard_get() == "SECOND NODE ADDON":
                    break
            except tk.TclError:
                pass
            time.sleep(0.02)
        self.assertEqual(app.clipboard_get(), "SECOND NODE ADDON")
        self.assertNotIn(stale_addon, app.clipboard_get())

        # A failed refresh must not revive the discarded result, even when a
        # stale addon is re-injected with the original node's scope.
        second.maps_status = 404
        app._refresh_maps()
        self._wait_for_status(app, local_app.NODE_NOT_FOUND_MESSAGE)
        self.assertFalse(app._reconvert_result_active())
        self.assertEqual(str(app.copy_addon_button.cget("state")), "disabled")
        app.reconvert_addon = stale_addon
        app.reconvert_map_id = "fresh-map-2"
        app.reconvert_source_map_id = "node-map-1"
        app.reconvert_scope = source_scope
        self.assertFalse(app._reconvert_export_is_current())

    def test_provider_and_data_dir_changes_discard_reconvert_addon(self):
        node = start_fake_node(maps=[dict(NODE_LIST_ENTRY)])
        self.addCleanup(stop_fake_node, node)
        app, data_dir = self._node_maps_app(node)
        app._show_maps([dict(NODE_LIST_ENTRY, _source="node")])

        def arm() -> None:
            app.reconvert_addon = 'local u="old-token"'
            app.reconvert_map_id = "fresh-map-2"
            app.reconvert_source_map_id = "node-map-1"
            app.reconvert_scope = app._map_scope()

        arm()
        app.apply_settings(
            local_app.AppSettings(
                provider=local_app.PROVIDER_MANUAL, data_dir=str(data_dir)
            ),
            "",
            "",
        )
        self.assertEqual(app.reconvert_addon, "")
        self.assertIsNone(app.reconvert_scope)
        self.assertIn("Map source changed", app.status_var.get())

        arm()
        app.apply_settings(
            local_app.AppSettings(
                provider=local_app.PROVIDER_MANUAL,
                data_dir=str(self.root / "other-data"),
            ),
            "",
            "",
        )
        self.assertEqual(app.reconvert_addon, "")
        self.assertIsNone(app.reconvert_scope)
        self.assertIn("Map source changed", app.status_var.get())

    def test_deleting_map_discards_reconvert_addon(self):
        node = start_fake_node(maps=[dict(NODE_LIST_ENTRY)])
        self.addCleanup(stop_fake_node, node)
        app, _data_dir = self._node_maps_app(node)
        app._show_maps([dict(NODE_LIST_ENTRY, _source="node")])
        self._select_first_map(app)
        app.reconvert_addon = 'local u="old-token"'
        app.reconvert_map_id = "fresh-map-2"
        app.reconvert_source_map_id = "node-map-1"
        app.reconvert_scope = app._map_scope()

        with mock.patch.object(local_app.messagebox, "askyesno", return_value=True):
            app.delete_map_button.invoke()
        deadline = time.monotonic() + 8.0
        while time.monotonic() < deadline and node.deleted_maps == []:
            app.update()
            time.sleep(0.02)
        self.assertEqual(node.deleted_maps, ["node-map-1"])
        deadline = time.monotonic() + 8.0
        while time.monotonic() < deadline and app.reconvert_addon:
            app.update()
            time.sleep(0.02)
        self.assertEqual(app.reconvert_addon, "")
        self.assertIsNone(app.reconvert_scope)

    def test_deleting_unrelated_map_keeps_reconvert_result(self):
        stale_addon = 'local u="old-token"'
        node = start_fake_node(
            maps=[
                dict(NODE_LIST_ENTRY),
                {**NODE_LIST_ENTRY, "id": "other-map", "name": "Other Map"},
            ]
        )
        self.addCleanup(stop_fake_node, node)
        app, _data_dir = self._node_maps_app(node)
        app._show_maps(
            [
                dict(NODE_LIST_ENTRY, _source="node"),
                {
                    **NODE_LIST_ENTRY,
                    "id": "other-map",
                    "name": "Other Map",
                    "_source": "node",
                },
            ]
        )
        other = next(
            i
            for i in range(app.maps_list.size())
            if "other-map" in app.maps_list.get(i)
        )
        app.maps_list.selection_clear(0, "end")
        app.maps_list.selection_set(other)
        app.maps_list.event_generate("<<ListboxSelect>>")
        app.update()
        app.reconvert_addon = stale_addon
        app.reconvert_map_id = "fresh-map-2"
        app.reconvert_source_map_id = "node-map-1"
        scope = app._map_scope()
        app.reconvert_scope = scope

        with mock.patch.object(local_app.messagebox, "askyesno", return_value=True):
            app.delete_map_button.invoke()
        deadline = time.monotonic() + 8.0
        while time.monotonic() < deadline and not node.deleted_maps:
            app.update()
            time.sleep(0.02)
        self.assertEqual(node.deleted_maps, ["other-map"])
        self.assertEqual(app.reconvert_addon, stale_addon)
        self.assertEqual(app.reconvert_scope, scope)

    def test_reconvert_result_without_scope_is_not_exportable(self):
        node = start_fake_node(maps=[dict(NODE_LIST_ENTRY)])
        self.addCleanup(stop_fake_node, node)
        app, _data_dir = self._node_maps_app(node)
        app._show_maps([dict(NODE_LIST_ENTRY, _source="node")])
        app.reconvert_addon = 'local u="old-token"'
        app.reconvert_map_id = "fresh-map-2"
        app.reconvert_source_map_id = "node-map-1"
        app.reconvert_scope = None
        self.assertFalse(app._reconvert_result_active())
        self.assertFalse(app._reconvert_export_is_current())

    def test_late_reconvert_reply_after_node_switch_is_ignored(self):
        stale_addon = 'local u="stale-reconvert-token"'
        gate = threading.Event()
        arrived = threading.Event()
        first = start_fake_node(
            maps=[dict(NODE_LIST_ENTRY)],
            jobs_status=202,
            job_steps=[
                {
                    "state": "done",
                    "result": {
                        "id": "fresh-map-2",
                        "token": "stale-new-token",
                        "addon": stale_addon,
                        "url": NODE_PUBLIC_URL,
                    },
                }
            ],
            job_gate=gate,
            job_arrived=arrived,
        )
        self.addCleanup(stop_fake_node, first)
        second = start_fake_node(maps=[dict(NODE_LIST_ENTRY)])
        self.addCleanup(stop_fake_node, second)
        app, data_dir = self._node_maps_app(first)
        app._show_maps([dict(NODE_LIST_ENTRY, _source="node")])
        self._select_first_map(app)
        app._reconvert_selected_map()
        self.assertTrue(arrived.wait(8.0), "the reconvert job was never polled")

        local_app.save_node_session(
            data_dir,
            str(second.session_token),
            time.time() + 3600.0,
            str(second.base_url),
        )
        app.settings.nodes = [
            {"name": "First", "url": str(first.base_url)},
            {"name": "Second", "url": str(second.base_url)},
        ]
        app.settings.active_node = "First"
        app._update_node_selector()
        app.node_selector_var.set("Second")
        app._on_node_selected()
        gate.set()

        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline and "Ignored a stale node reply" not in (
            app.log_text.get("1.0", "end")
        ):
            app.update()
            time.sleep(0.02)
        self.assertIn("Ignored a stale node reply", app.log_text.get("1.0", "end"))
        self.assertNotIn("Reconverted as new map id", app.status_var.get())
        self.assertEqual(app.reconvert_addon, "")
        self.assertIsNone(app.reconvert_scope)
        self.assertEqual(str(app.copy_button.cget("state")), "disabled")
        self.assertEqual(str(app.save_button.cget("state")), "disabled")
        self.assertNotIn(stale_addon, app.script_text.get("1.0", "end"))
        # The late reply's secrets are still registered for redaction.
        self.assertIn("stale-new-token", app._node_client_secrets)

    def test_late_serve_ready_after_node_switch_is_ignored(self):
        stale_addon = "-- stale served addon"
        gate = threading.Event()
        arrived = threading.Event()
        first = start_fake_node(
            maps=[dict(NODE_LIST_ENTRY)],
            addon_script=stale_addon,
            addon_gate=gate,
            addon_arrived=arrived,
        )
        self.addCleanup(stop_fake_node, first)
        second = start_fake_node(maps=[dict(NODE_LIST_ENTRY)])
        self.addCleanup(stop_fake_node, second)
        app, data_dir = self._node_maps_app(first)
        app._show_maps([dict(NODE_LIST_ENTRY, _source="node")])
        self._select_first_map(app)
        app.serve_map_button.invoke()
        self.assertTrue(arrived.wait(8.0), "the addon request never arrived")

        local_app.save_node_session(
            data_dir,
            str(second.session_token),
            time.time() + 3600.0,
            str(second.base_url),
        )
        app.settings.nodes = [
            {"name": "First", "url": str(first.base_url)},
            {"name": "Second", "url": str(second.base_url)},
        ]
        app.settings.active_node = "First"
        app._update_node_selector()
        app.node_selector_var.set("Second")
        app._on_node_selected()
        gate.set()

        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline and "Ignored a stale node reply" not in (
            app.log_text.get("1.0", "end")
        ):
            app.update()
            time.sleep(0.02)
        self.assertIn("Ignored a stale node reply", app.log_text.get("1.0", "end"))
        self.assertIsNone(app.addon_path)
        self.assertFalse(app.ready)
        self.assertEqual(app.script_text.get("1.0", "end").strip(), "")
        self.assertEqual(str(app.copy_button.cget("state")), "disabled")
        self.assertEqual(str(app.save_button.cget("state")), "disabled")
        try:
            clipboard = app.clipboard_get()
        except tk.TclError:
            clipboard = ""
        self.assertNotIn(stale_addon, clipboard)

    def test_late_addon_copy_after_provider_switch_is_ignored(self):
        stale_addon = "-- stale copied addon"
        gate = threading.Event()
        arrived = threading.Event()
        node = start_fake_node(
            maps=[dict(NODE_LIST_ENTRY)],
            addon_script=stale_addon,
            addon_gate=gate,
            addon_arrived=arrived,
        )
        self.addCleanup(stop_fake_node, node)
        app, data_dir = self._node_maps_app(node)
        app._show_maps([dict(NODE_LIST_ENTRY, _source="node")])
        self._select_first_map(app)
        try:
            app.clipboard_clear()
        except tk.TclError:
            pass
        app.copy_addon_button.invoke()
        self.assertTrue(arrived.wait(8.0), "the addon request never arrived")

        app.apply_settings(
            local_app.AppSettings(
                provider=local_app.PROVIDER_MANUAL, data_dir=str(data_dir)
            ),
            "",
            "",
        )
        gate.set()

        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline and "Ignored a stale node reply" not in (
            app.log_text.get("1.0", "end")
        ):
            app.update()
            time.sleep(0.02)
        self.assertIn("Ignored a stale node reply", app.log_text.get("1.0", "end"))
        try:
            clipboard = app.clipboard_get()
        except tk.TclError:
            clipboard = ""
        self.assertNotIn(stale_addon, clipboard)
        self.assertIn("Ignored a stale node reply", app.status_var.get())

    def test_late_management_error_after_node_switch_is_ignored(self):
        gate = threading.Event()
        arrived = threading.Event()
        first = start_fake_node(
            maps=[dict(NODE_LIST_ENTRY)],
            addon_status=404,
            error_body="stale node A failure",
            addon_gate=gate,
            addon_arrived=arrived,
        )
        self.addCleanup(stop_fake_node, first)
        second = start_fake_node(maps=[dict(NODE_LIST_ENTRY)])
        self.addCleanup(stop_fake_node, second)
        app, data_dir = self._node_maps_app(first)
        app._show_maps([dict(NODE_LIST_ENTRY, _source="node")])
        self._select_first_map(app)
        app.copy_addon_button.invoke()
        self.assertTrue(arrived.wait(8.0), "the addon request never arrived")

        local_app.save_node_session(
            data_dir,
            str(second.session_token),
            time.time() + 3600.0,
            str(second.base_url),
        )
        app.settings.nodes = [
            {"name": "First", "url": str(first.base_url)},
            {"name": "Second", "url": str(second.base_url)},
        ]
        app.settings.active_node = "First"
        app._update_node_selector()
        app.node_selector_var.set("Second")
        app._on_node_selected()
        gate.set()

        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline and "Ignored a stale node reply" not in (
            app.log_text.get("1.0", "end")
        ):
            app.update()
            time.sleep(0.02)
        log = app.log_text.get("1.0", "end")
        self.assertIn("Ignored a stale node reply", log)
        self.assertNotIn("stale node A failure", log)
        self.assertNotIn("stale node A failure", app.status_var.get())

    def test_late_reconvert_job_updates_after_node_switch_are_ignored(self):
        gate = threading.Event()
        arrived = threading.Event()
        first = start_fake_node(
            maps=[dict(NODE_LIST_ENTRY)],
            jobs_status=202,
            job_steps=[
                {
                    "state": "queued",
                    "position": 1,
                    "logs": [{"seq": 7, "text": "STALE JOB LOG"}],
                },
                {
                    "state": "done",
                    "result": {
                        "id": "fresh-map-2",
                        "token": "stale-token",
                        "addon": "-- stale addon",
                        "url": NODE_PUBLIC_URL,
                    },
                },
            ],
            job_gate=gate,
            job_arrived=arrived,
        )
        self.addCleanup(stop_fake_node, first)
        second = start_fake_node(maps=[dict(NODE_LIST_ENTRY)])
        self.addCleanup(stop_fake_node, second)
        app, data_dir = self._node_maps_app(first)
        app._show_maps([dict(NODE_LIST_ENTRY, _source="node")])
        self._select_first_map(app)
        app._reconvert_selected_map()
        self.assertTrue(arrived.wait(8.0), "the reconvert job was never polled")

        local_app.save_node_session(
            data_dir,
            str(second.session_token),
            time.time() + 3600.0,
            str(second.base_url),
        )
        app.settings.nodes = [
            {"name": "First", "url": str(first.base_url)},
            {"name": "Second", "url": str(second.base_url)},
        ]
        app.settings.active_node = "First"
        app._update_node_selector()
        app.node_selector_var.set("Second")
        app._on_node_selected()
        gate.set()

        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline and (
            app.workflow is not None
            or "Ignored a stale node reply" not in app.log_text.get("1.0", "end")
        ):
            app.update()
            time.sleep(0.02)
        log = app.log_text.get("1.0", "end")
        self.assertIsNone(app.workflow, "a stale stop left the workflow running")
        self.assertIn("Ignored a stale node reply", log)
        self.assertNotIn("STALE JOB LOG", log)
        self.assertNotIn("STALE JOB LOG", app.status_var.get())
        self.assertNotIn("-- stale addon", app.script_text.get("1.0", "end"))

    def test_stale_reconvert_reply_does_not_erase_newer_result(self):
        node = start_fake_node(maps=[dict(NODE_LIST_ENTRY)])
        self.addCleanup(stop_fake_node, node)
        app, _data_dir = self._node_maps_app(node)
        app._show_maps([dict(NODE_LIST_ENTRY, _source="node")])
        fresh_addon = "VALID NEWER ADDON"
        app.reconvert_addon = fresh_addon
        app.reconvert_map_id = "newer-fresh-map"
        app.reconvert_source_map_id = "newer-source"
        app.reconvert_scope = app._map_scope()
        app._set_script_text(fresh_addon)
        app.copy_button.configure(state="normal")
        stale_tag = (
            app._map_context_generation - 1,
            app._map_scope(),
            0,
            object(),
        )
        app.ui_events.put(
            (
                "node_reconvert_ready",
                (
                    stale_tag,
                    ["old-token"],
                    "STALE OLDER ADDON",
                    "https://stale.example",
                    "older-fresh-map",
                ),
            )
        )
        deadline = time.monotonic() + 8.0
        while time.monotonic() < deadline and "Ignored a stale node reply" not in (
            app.log_text.get("1.0", "end")
        ):
            app.update()
            time.sleep(0.02)
        self.assertEqual(app.reconvert_addon, fresh_addon)
        self.assertIn(fresh_addon, app.script_text.get("1.0", "end"))
        self.assertNotIn("STALE OLDER ADDON", app.script_text.get("1.0", "end"))
        self.assertEqual(str(app.copy_button.cget("state")), "normal")

    def test_node_switch_clears_public_url_and_summary(self):
        first = start_fake_node(maps=[dict(NODE_LIST_ENTRY)])
        second = start_fake_node(maps=[dict(NODE_LIST_ENTRY)])
        self.addCleanup(stop_fake_node, first)
        self.addCleanup(stop_fake_node, second)
        app, data_dir = self._node_maps_app(first)
        app.public_url = "https://stale.example/map"
        app.summary_var.set("stale summary")
        app.ready = True
        app._set_script_text("stale addon")
        local_app.save_node_session(
            data_dir,
            str(second.session_token),
            time.time() + 3600.0,
            str(second.base_url),
        )
        app.settings.nodes = [
            {"name": "First", "url": str(first.base_url)},
            {"name": "Second", "url": str(second.base_url)},
        ]
        app.settings.active_node = "First"
        app._update_node_selector()
        app.node_selector_var.set("Second")
        app._on_node_selected()

        self.assertEqual(app.public_url, "")
        self.assertEqual(app.summary_var.get(), "")
        self.assertFalse(app.ready)
        self.assertEqual(app.script_text.get("1.0", "end").strip(), "")
        self.assertEqual(str(app.copy_button.cget("state")), "disabled")

    def test_stale_maps_reply_after_data_dir_change_is_ignored(self):
        gate = threading.Event()
        arrived = threading.Event()
        node = start_fake_node(
            maps=[dict(NODE_LIST_ENTRY)], maps_gate=gate, maps_arrived=arrived
        )
        self.addCleanup(stop_fake_node, node)
        app, _data_dir = self._node_maps_app(node)
        app._refresh_maps()
        self.assertTrue(arrived.wait(8.0), "the maps request never arrived")

        # Same node, different data folder: the in-flight reply was fetched
        # with the old folder's session and must never repaint the new list.
        settings = local_app.AppSettings(data_dir=str(self.root / "other-data"))
        settings.nodes = list(app.settings.nodes)
        settings.active_node = app.settings.active_node
        settings.provider = local_app.PROVIDER_NODE
        app.apply_settings(settings, "", "")
        app.update()
        gate.set()

        deadline = time.monotonic() + 8.0
        while time.monotonic() < deadline and not node.maps_replied:
            app.update()
            time.sleep(0.02)
        for _ in range(10):
            app.update()
            time.sleep(0.02)
        entries = [app.maps_list.get(i) for i in range(app.maps_list.size())]
        self.assertFalse(any("node-map-1" in entry for entry in entries), entries)
        self.assertTrue(any("No published maps" in entry for entry in entries), entries)
        self.assertNotIn(
            "Loaded 1 map(s) from the node.", app.log_text.get("1.0", "end")
        )

    def test_node_serve_pending_keeps_copy_save_disabled(self):
        gate = threading.Event()
        arrived = threading.Event()
        node = start_fake_node(
            maps=[dict(NODE_LIST_ENTRY)],
            addon_script="FRESH ADDON",
            addon_gate=gate,
            addon_arrived=arrived,
        )
        self.addCleanup(stop_fake_node, node)
        app, _data_dir = self._node_maps_app(node)
        app._show_maps([dict(NODE_LIST_ENTRY, _source="node")])
        self._select_first_map(app)

        # A previous map was ready; its addon is on screen but is about to be
        # replaced by the fresh server addon.
        app.ready = True
        app._set_script_text("OLD ADDON")
        app.copy_button.configure(state="normal")
        app.save_button.configure(state="normal")
        try:
            app.clipboard_clear()
            app.clipboard_append("SENTINEL")
        except tk.TclError:
            pass

        app.serve_map_button.invoke()
        self.assertTrue(arrived.wait(8.0), "the addon request never arrived")
        self.assertFalse(app.ready)
        self.assertEqual(str(app.copy_button.cget("state")), "disabled")
        self.assertEqual(str(app.save_button.cget("state")), "disabled")
        self.assertEqual(app.script_text.get("1.0", "end").strip(), "")
        app._copy_script()
        try:
            self.assertEqual(app.clipboard_get(), "SENTINEL")
        except tk.TclError:
            pass

        gate.set()
        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline and not app.ready:
            app.update()
            time.sleep(0.02)
        self.assertTrue(app.ready, app.status_var.get())
        self.assertIn("FRESH ADDON", app.script_text.get("1.0", "end"))
        self.assertEqual(str(app.copy_button.cget("state")), "normal")

    def test_distinct_node_action_errors_are_all_reported(self):
        gate = threading.Event()
        arrived = threading.Event()
        node = start_fake_node(
            maps=[dict(NODE_LIST_ENTRY)],
            addon_status=500,
            error_body="DISTINCT ACTION FAILURE",
            addon_gate=gate,
            addon_arrived=arrived,
        )
        self.addCleanup(stop_fake_node, node)
        app, _data_dir = self._node_maps_app(node)
        app._show_maps([dict(NODE_LIST_ENTRY, _source="node")])
        self._select_first_map(app)

        app.serve_map_button.invoke()
        self.assertTrue(arrived.wait(8.0), "the serve request never arrived")
        # Starting a second action before the first reply advances the old
        # shared error serial; both failures still belong to this node.
        app.copy_addon_button.invoke()
        deadline = time.monotonic() + 8.0
        addon_requests: list[dict[str, object]] = []
        while time.monotonic() < deadline:
            app.update()
            addon_requests = [
                item
                for item in node.requests
                if urlsplit(str(item["path"])).path == "/v1/addon"
            ]
            if len(addon_requests) >= 2:
                break
            time.sleep(0.02)
        self.assertGreaterEqual(len(addon_requests), 2, addon_requests)
        gate.set()

        deadline = time.monotonic() + 10.0
        log = ""
        while time.monotonic() < deadline:
            app.update()
            log = app.log_text.get("1.0", "end")
            if log.count("DISTINCT ACTION FAILURE") >= 2:
                break
            time.sleep(0.02)
        self.assertEqual(log.count("DISTINCT ACTION FAILURE"), 2, log)
        self.assertNotIn("Ignored a stale node reply", log)

    def test_serve_supersedes_inflight_reconvert_result(self):
        reconvert_addon = 'local u="stale-reconvert-token"'
        job_gate = threading.Event()
        job_arrived = threading.Event()
        addon_gate = threading.Event()
        addon_arrived = threading.Event()
        node = start_fake_node(
            maps=[dict(NODE_LIST_ENTRY)],
            jobs_status=202,
            job_steps=[
                {"state": "queued", "position": 1},
                {
                    "state": "done",
                    "result": {
                        "id": "fresh-map-2",
                        "token": "fresh-map-token",
                        "addon": reconvert_addon,
                        "url": NODE_PUBLIC_URL,
                    },
                },
            ],
            job_gate=job_gate,
            job_arrived=job_arrived,
            addon_script="SERVED ADDON",
            addon_gate=addon_gate,
            addon_arrived=addon_arrived,
        )
        self.addCleanup(stop_fake_node, node)
        app, _data_dir = self._node_maps_app(node)
        app._show_maps([dict(NODE_LIST_ENTRY, _source="node")])
        self._select_first_map(app)

        app._reconvert_selected_map()
        self.assertTrue(job_arrived.wait(8.0), "the reconvert job was never polled")
        app.serve_map_button.invoke()
        self.assertTrue(addon_arrived.wait(8.0), "the serve request never arrived")

        # The reconvert finishes while the serve request is still gated: its
        # late result must not come back after the user switched to serving.
        job_gate.set()
        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline and (
            "Ignored a stale node reply" not in app.log_text.get("1.0", "end")
            or app.workflow is not None
        ):
            app.update()
            time.sleep(0.02)
        self.assertIn("Ignored a stale node reply", app.log_text.get("1.0", "end"))
        self.assertIsNone(app.workflow, "the reconvert stop did not clean up")
        self.assertEqual(app.reconvert_addon, "")
        self.assertNotIn(reconvert_addon, app.script_text.get("1.0", "end"))
        self.assertFalse(app.ready)

        # An older successful serve reply is still valid in the same context.
        addon_gate.set()
        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline and not app.ready:
            app.update()
            time.sleep(0.02)
        self.assertTrue(app.ready, app.status_var.get())
        self.assertIn("SERVED ADDON", app.script_text.get("1.0", "end"))
        self.assertEqual(str(app.copy_button.cget("state")), "normal")
        app._copy_script()
        self.assertEqual(app.clipboard_get(), "SERVED ADDON")
        self.assertNotIn(reconvert_addon, app.clipboard_get())

        # Copy addon from the map list also exports the served map's addon.
        app.copy_addon_button.invoke()
        deadline = time.monotonic() + 8.0
        while time.monotonic() < deadline and app.clipboard_get() != "SERVED ADDON":
            app.update()
            time.sleep(0.02)
        self.assertEqual(app.clipboard_get(), "SERVED ADDON")
        self.assertNotIn(reconvert_addon, app.clipboard_get())

    def test_serve_reply_before_reconvert_stop_keeps_served_addon(self):
        reconvert_addon = 'local u="other-stale-token"'
        job_gate = threading.Event()
        job_arrived = threading.Event()
        addon_gate = threading.Event()
        addon_arrived = threading.Event()
        node = start_fake_node(
            maps=[dict(NODE_LIST_ENTRY)],
            jobs_status=202,
            job_steps=[
                {
                    "state": "done",
                    "result": {
                        "id": "fresh-map-2",
                        "token": "fresh-map-token",
                        "addon": reconvert_addon,
                        "url": NODE_PUBLIC_URL,
                    },
                }
            ],
            job_gate=job_gate,
            job_arrived=job_arrived,
            addon_script="SERVED ADDON",
            addon_gate=addon_gate,
            addon_arrived=addon_arrived,
        )
        self.addCleanup(stop_fake_node, node)
        app, _data_dir = self._node_maps_app(node)
        app._show_maps([dict(NODE_LIST_ENTRY, _source="node")])
        self._select_first_map(app)

        app._reconvert_selected_map()
        self.assertTrue(job_arrived.wait(8.0), "the reconvert job was never polled")
        app.serve_map_button.invoke()
        self.assertTrue(addon_arrived.wait(8.0), "the serve request never arrived")

        # The served addon arrives before the reconvert job finishes.
        addon_gate.set()
        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline and not app.ready:
            app.update()
            time.sleep(0.02)
        self.assertTrue(app.ready, app.status_var.get())

        job_gate.set()
        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline and app.workflow is not None:
            app.update()
            time.sleep(0.02)
        self.assertIsNone(app.workflow)
        self.assertEqual(app.reconvert_addon, "")
        self.assertTrue(app.ready, "a stale stop cleared the newer served result")
        self.assertIn("SERVED ADDON", app.script_text.get("1.0", "end"))
        self.assertEqual(str(app.copy_button.cget("state")), "normal")
        app._copy_script()
        self.assertEqual(app.clipboard_get(), "SERVED ADDON")

    def test_delete_source_during_reconvert_discards_late_result(self):
        reconvert_addon = 'local u="deleted-source-token"'
        job_gate = threading.Event()
        job_arrived = threading.Event()
        node = start_fake_node(
            maps=[dict(NODE_LIST_ENTRY)],
            jobs_status=202,
            job_steps=[
                {
                    "state": "done",
                    "result": {
                        "id": "fresh-map-2",
                        "token": "fresh-map-token",
                        "addon": reconvert_addon,
                        "url": NODE_PUBLIC_URL,
                    },
                }
            ],
            job_gate=job_gate,
            job_arrived=job_arrived,
        )
        self.addCleanup(stop_fake_node, node)
        app, _data_dir = self._node_maps_app(node)
        app._show_maps([dict(NODE_LIST_ENTRY, _source="node")])
        self._select_first_map(app)

        app._reconvert_selected_map()
        self.assertTrue(job_arrived.wait(8.0), "the reconvert job was never polled")
        with mock.patch.object(local_app.messagebox, "askyesno", return_value=True):
            app.delete_map_button.invoke()
        deadline = time.monotonic() + 8.0
        while time.monotonic() < deadline and not node.deleted_maps:
            app.update()
            time.sleep(0.02)
        self.assertEqual(node.deleted_maps, ["node-map-1"])

        # The DELETE cannot be recalled, but its late result cannot come back.
        job_gate.set()
        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline and (
            "Ignored a stale node reply" not in app.log_text.get("1.0", "end")
            or app.workflow is not None
        ):
            app.update()
            time.sleep(0.02)
        self.assertIn("Ignored a stale node reply", app.log_text.get("1.0", "end"))
        self.assertIsNone(app.workflow)
        self.assertEqual(app.reconvert_addon, "")
        self.assertEqual(app.reconvert_source_map_id, "")
        self.assertNotIn(reconvert_addon, app.script_text.get("1.0", "end"))
        self.assertNotIn("Reconverted as new map id", app.status_var.get())
        self.assertNotIn("Reconverted as new map id", app.log_text.get("1.0", "end"))

    def test_unchecked_sign_text_opts_into_signs_on_node_requests(self):
        node = start_fake_node(maps=[dict(NODE_LIST_ENTRY)], addon_script="ADDON")
        self.addCleanup(stop_fake_node, node)
        app, _data_dir = self._node_maps_app(node)
        app._show_maps([dict(NODE_LIST_ENTRY, _source="node")])
        self._wait_for_entry(app, "Server Map")
        self._select_first_map(app)
        app.remove_sign_text_var.set(False)

        for invoke in (app.serve_map_button.invoke, app.copy_addon_button.invoke):
            before = len(node.requests)
            invoke()
            deadline = time.monotonic() + 8.0
            while time.monotonic() < deadline and len(node.requests) <= before:
                app.update()
                time.sleep(0.02)
            addons = [
                item
                for item in node.requests[before:]
                if urlsplit(str(item["path"])).path == "/v1/addon"
            ]
            self.assertTrue(addons, node.requests[before:])
            self.assertIn("signs=1&remove_text=0", str(addons[0]["path"]))

    def test_reconvert_honours_sign_text_checkbox(self):
        node = start_fake_node(
            maps=[dict(NODE_LIST_ENTRY)],
            jobs_status=202,
            job_steps=[{"state": "queued", "position": 1}],
        )
        self.addCleanup(stop_fake_node, node)
        app, _data_dir = self._node_maps_app(node)
        app._show_maps([dict(NODE_LIST_ENTRY, _source="node")])
        self._wait_for_entry(app, "Server Map")
        self._select_first_map(app)
        app.remove_sign_text_var.set(False)

        app._reconvert_selected_map()
        deadline = time.monotonic() + 8.0
        posts: list[dict[str, object]] = []
        while time.monotonic() < deadline:
            app.update()
            posts = [
                item
                for item in node.requests
                if urlsplit(str(item["path"])).path == "/v1/jobs"
                and "fresh=1" in str(item["path"])
            ]
            if posts:
                break
            time.sleep(0.02)
        self.assertTrue(posts, node.requests)
        self.assertIn("signs=1&remove_text=0", str(posts[0]["path"]))
        self.assertNotIn("remove_text=1", str(posts[0]["path"]))

    def test_later_failed_map_refresh_keeps_reconvert_result_exportable(self):
        fresh_addon = 'local u="fresh-token"'
        node = start_fake_node(
            maps=[dict(NODE_LIST_ENTRY)],
            jobs_status=202,
            job_steps=[
                {
                    "state": "done",
                    "result": {
                        "id": "fresh-map-2",
                        "token": "fresh-map-token",
                        "addon": fresh_addon,
                        "url": NODE_PUBLIC_URL,
                    },
                }
            ],
        )
        self.addCleanup(stop_fake_node, node)
        app, _data_dir = self._node_maps_app(node)
        app._show_maps([dict(NODE_LIST_ENTRY, _source="node")])
        self._select_first_map(app)
        app._reconvert_selected_map()
        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline and not app.reconvert_addon:
            app.update()
            time.sleep(0.02)
        self.assertTrue(app.reconvert_addon)

        node.maps_status = 404
        app._refresh_maps()
        self._wait_for_status(app, local_app.NODE_NOT_FOUND_MESSAGE)
        self.assertEqual(app.reconvert_addon, fresh_addon)
        self.assertEqual(app.reconvert_map_id, "fresh-map-2")
        self.assertEqual(str(app.copy_addon_button.cget("state")), "normal")
        self.assertEqual(app.addon_path, None)

        app.copy_addon_button.invoke()
        self.assertEqual(app.clipboard_get(), fresh_addon)
        self.assertIn("fresh-map-2", app.status_var.get())

    def test_reconvert_as_new_reports_unsupported_nodes(self):
        node = start_fake_node(
            maps=[dict(NODE_LIST_ENTRY)],
            jobs_status=202,
            fresh_jobs_supported=False,
        )
        self.addCleanup(stop_fake_node, node)
        app, data_dir = self._node_maps_app(node)
        old = data_dir / "addons" / "node-map-1-scprp.lua"
        old.parent.mkdir(parents=True, exist_ok=True)
        old.write_text("OLD ADDON", encoding="utf-8")
        app._show_maps([dict(NODE_LIST_ENTRY, _source="node")])
        self._select_first_map(app)
        self.assertEqual(str(app.reconvert_button.cget("state")), "normal")

        with mock.patch.object(local_app.messagebox, "showerror") as error:
            app._reconvert_selected_map()
            self._wait_for_status(app, "Failed.")
        self.assertTrue(error.called)
        self.assertEqual(old.read_text(encoding="utf-8"), "OLD ADDON")
        self.assertEqual(app.reconvert_addon, "")

    def test_ready_shows_conversion_quality_without_credentials(self):
        app = self._app_with_addon("-- generated addon\n")
        secret = "node-secret-token-1234"
        app.api_key = secret
        ready = {
            "event": "ready",
            "publicUrl": NODE_PUBLIC_URL,
            "map": {
                "name": "Test Map",
                "total": 3,
                "sourceParts": 4,
                "exportedParts": 3,
                "warnings": [f"terrain warning mentions {secret}"],
                "issueCounts": {
                    "union_box": 2,
                    "union_rebuilt": 1,
                    "union_whole_shapes": 1,
                    "union_shapes_unreadable": 0,
                    "terrain_meshes": 3,
                    "terrain_colliders": 9,
                    "terrain_new_uploads": 2,
                    "terrain_in_review": 1,
                    "double_sided_fixed": 4,
                    "mesh_shape_colliders": 5,
                    "pbr_approximation": 6,
                },
            },
        }
        app._show_ready(ready)
        app.update()
        log = app.log_text.get("1.0", "end")
        self.assertIn("Conversion quality:", log)
        self.assertIn(
            "Unions: 2 union boxes, 1 rebuilt union, 1 whole-shape union, "
            "0 unreadable union shapes",
            log,
        )
        self.assertIn(
            "Terrain: 3 terrain mesh assets, 9 terrain colliders, "
            "2 new uploads, 1 review-pending asset",
            log,
        )
        self.assertIn("Fixes: 4 double-sided fixes", log)
        self.assertIn("Shape colliders: 5 mesh shape colliders", log)
        self.assertIn("Unsupported / approximations: 6 PBR approximations", log)
        self.assertIn("conversion details in Log", app.summary_var.get())
        self.assertNotIn(secret, log)

    def test_ready_without_metadata_has_no_quality_report(self):
        app = self._app_with_addon("-- generated addon\n")
        app._show_ready(
            {
                "event": "ready",
                "publicUrl": NODE_PUBLIC_URL,
                "map": {"name": "Test Map", "total": 1, "warnings": []},
            }
        )
        app.update()
        self.assertNotIn("Conversion quality:", app.log_text.get("1.0", "end"))
        self.assertNotIn("conversion details in Log", app.summary_var.get())

    def test_stop_after_ready_keeps_status_and_export_buttons(self):
        """Stop during Running ends cleanly without hiding a valid result."""
        app = self.app = local_app.LocalApp((sys.executable, str(self.bot)))
        app.settings = local_app.AppSettings(
            provider=local_app.PROVIDER_MANUAL,
            public_url="https://maps.example",
            port=8787,
            data_dir=str(self.root / "data"),
        )
        errors: list[str] = []
        with mock.patch.object(
            local_app.messagebox,
            "showerror",
            side_effect=lambda title, message, **_: errors.append(message),
        ), mock.patch.dict(os.environ, {"FAKE_RECORD": str(self.record)}):
            app._on_drop(SimpleNamespace(data=app.tk.call("list", str(self.input))))
            self._wait_for_ready(app)
            script = app.script_text.get("1.0", "end-1c")
            self.assertIn("-- generated addon", script)
            self.assertEqual(str(app.copy_button.cget("state")), "normal")
            self.assertEqual(str(app.save_button.cget("state")), "normal")

            app._stop()
            self._wait_for_var(app, app.status_var, "Stopped.")
            self.assertIsNone(app.workflow)
            self.assertTrue(app.ready)
            self.assertEqual(str(app.copy_button.cget("state")), "normal")
            self.assertEqual(str(app.save_button.cget("state")), "normal")
            self.assertEqual(app.script_text.get("1.0", "end-1c"), script)
            app._copy_script()
            self.assertEqual(app.clipboard_get(), script)
        self.assertEqual(errors, [])

    def test_node_map_actions_are_blocked_during_an_import(self):
        """Map buttons and their handlers refuse to act under an import."""
        gate = threading.Event()
        arrived = threading.Event()
        node = start_fake_node(
            maps=[dict(NODE_LIST_ENTRY)],
            jobs_status=202,
            job_steps=[
                {"state": "queued", "position": 1},
                {"state": "done", "result": dict(JOB_RESULT)},
            ],
            job_gate=gate,
            job_arrived=arrived,
        )
        self.addCleanup(stop_fake_node, node)
        app, _data_dir = self._node_maps_app(node)
        app._refresh_maps()
        self._wait_for_entry(app, "Server Map")
        self._select_first_map(app)
        self.assertEqual(str(app.serve_map_button.cget("state")), "normal")

        with mock.patch.dict(os.environ, {"FAKE_RECORD": str(self.record)}):
            app._on_drop(SimpleNamespace(data=app.tk.call("list", str(self.input))))
            self.assertTrue(arrived.wait(8.0), "the import job was never polled")
            self.assertIsNotNone(app.workflow)
            for name in (
                "serve_map_button",
                "rename_map_button",
                "copy_addon_button",
                "delete_map_button",
                "reconvert_button",
            ):
                self.assertEqual(
                    str(getattr(app, name).cget("state")),
                    "disabled",
                    f"{name} stayed enabled during the import",
                )
            # The handlers are guarded too, not just the button states.
            app._serve_selected_map()
            self.assertIn("Stop the current map before serving", app.status_var.get())
            app._copy_map_addon()
            self.assertIn("Stop the current map before copying", app.status_var.get())
            with mock.patch.object(
                local_app.messagebox, "askyesno", return_value=True
            ) as confirm:
                app._delete_selected_map()
            self.assertFalse(confirm.called)
            self.assertIn("Stop the current map before deleting", app.status_var.get())
            self.assertEqual(
                [
                    item
                    for item in node.requests
                    if urlsplit(str(item["path"])).path
                    in {"/v1/addon", "/v1/map/node-map-1"}
                ],
                [],
            )
            gate.set()
            self._wait_for_ready(app)

    def test_rename_keeps_the_renamed_map_selected(self):
        # Patch settings_path so the alias save cannot touch operator settings.
        app, _settings_file, data_dir = self._fresh_node_app()
        self.app = app
        map_dir = data_dir / "maps" / "local-1"
        map_dir.mkdir(parents=True)
        (map_dir / "meta.json").write_text(
            '{"id":"local-1","name":"Local One","token":"local-token"}',
            encoding="utf-8",
        )
        app.settings = local_app.AppSettings(
            provider=local_app.PROVIDER_MANUAL,
            public_url="https://maps.example",
            port=8787,
            data_dir=str(data_dir),
        )
        app._refresh_maps()
        self._wait_for_entry(app, "Local One")
        self._select_first_map(app)
        self.assertEqual(str(app.rename_map_button.cget("state")), "normal")

        with mock.patch.object(
            local_app.simpledialog, "askstring", return_value="Kitchen Map"
        ):
            app.rename_map_button.invoke()
        app.update()
        self.assertEqual(app.maps_list.curselection(), (0,))
        self.assertIn("Kitchen Map", app.maps_list.get(0))
        self.assertEqual(str(app.rename_map_button.cget("state")), "normal")
        self.assertEqual(str(app.serve_map_button.cget("state")), "normal")
        self.assertEqual(str(app.copy_addon_button.cget("state")), "normal")
        self.assertIn("Map renamed to", app.status_var.get())

    def test_node_mode_never_targets_local_maps(self):
        node = start_fake_node()
        self.addCleanup(stop_fake_node, node)
        app = self.app = local_app.LocalApp((sys.executable, str(self.bot)))
        data_dir = self.root / "data"
        map_dir = data_dir / "maps" / "local-1"
        map_dir.mkdir(parents=True)
        (map_dir / "meta.json").write_text(
            '{"id":"local-1","name":"Local One","token":"local-token"}',
            encoding="utf-8",
        )
        # Deliberately no stored node session: local maps are listed as a
        # placeholder, but must not become node-actionable.
        app.settings = local_app.AppSettings(
            provider=local_app.PROVIDER_NODE,
            node_url=str(node.base_url),
            data_dir=str(data_dir),
            hide_onboarding=True,
        )
        app._refresh_maps()
        self._wait_for_entry(app, "Local One")
        self._select_first_map(app)
        self.assertEqual(app._maps_state, "ready")
        # Local maps may be listed (and renamed) before activation, but the
        # node endpoints must never be given their local ids/tokens.
        self.assertEqual(str(app.serve_map_button.cget("state")), "normal")

        app._serve_selected_map()
        self.assertIn("needs a node map", app.status_var.get())
        app._copy_map_addon()
        self.assertIn("needs a node map", app.status_var.get())
        with mock.patch.object(
            local_app.messagebox, "askyesno", return_value=True
        ) as confirm:
            app._delete_selected_map()
        self.assertIn("needs a node map", app.status_var.get())
        app._reconvert_selected_map()
        self.assertIn("node maps only", app.status_var.get())
        self.assertFalse(confirm.called)
        self.assertEqual(node.requests, [])
        self.assertIsNone(app.workflow)


class HeadlessGuiHarnessTests(unittest.TestCase):
    """Drive a real LocalApp on the module's private, isolated X display."""

    def setUp(self):
        if _GUI_DISPLAY is None or Image is None:
            self.skipTest("no private X display or Pillow available")
        self.temp = tempfile.TemporaryDirectory(prefix="scprp-headless-gui-")
        self.root_dir = Path(self.temp.name)
        self.bot = self.root_dir / "fake_bot.py"
        self.bot.write_text(FAKE_BOT, encoding="utf-8")
        self.input = self.root_dir / "map.rbxlx"
        self.input.write_text("<roblox/>", encoding="utf-8")
        self.app: local_app.LocalApp | None = None
        self.node: ThreadingHTTPServer | None = None
        notifier = mock.patch.object(local_app, "desktop_notify", return_value=True)
        self.notifier = notifier.start()
        self.addCleanup(notifier.stop)
        for name, value in (
            ("settings_path", self.root_dir / "settings.json"),
            ("default_data_dir", self.root_dir / "data"),
        ):
            patcher = mock.patch.object(local_app, name, return_value=value)
            patcher.start()
            self.addCleanup(patcher.stop)

    def tearDown(self):
        if self.node is not None:
            stop_fake_node(self.node)
            self.node = None
        if self.app is not None:
            self.app.shutdown()
            self.app = None
        gc.collect()
        self.temp.cleanup()

    def _pump_until(self, app, predicate, timeout: float = 12.0):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            app.update()
            if predicate():
                return
            time.sleep(0.02)
        self.fail(
            f"GUI interaction never completed: {app.status_var.get()!r} "
            f"entries={self._entries(app)!r} maps_state={app._maps_state!r}"
        )

    def _open_node_app(self, node, entry=None):
        app = self.app = local_app.LocalApp((sys.executable, str(self.bot)))
        app.settings.hide_onboarding = True
        app.settings.provider = local_app.PROVIDER_NODE
        app.settings.node_url = str(node.base_url)
        local_app.save_node_session(
            self.root_dir / "data",
            str(node.session_token),
            time.time() + 3600.0,
            str(node.base_url),
        )
        app._show_maps([dict(entry or NODE_LIST_ENTRY, _source="node")])
        self._pump_until(
            app,
            lambda: any("Server Map" in entry for entry in self._entries(app)),
            timeout=8.0,
        )
        self._select_first(app)
        return app

    def _entries(self, app) -> list[str]:
        return [app.maps_list.get(i) for i in range(app.maps_list.size())]

    def _select_first(self, app) -> None:
        # A periodic maps refresh can repaint the listbox just after a click;
        # reselect until the real selection event enables the map actions.
        deadline = time.monotonic() + 6.0
        while time.monotonic() < deadline:
            app.maps_list.selection_clear(0, "end")
            app.maps_list.selection_set(0)
            app.maps_list.event_generate("<<ListboxSelect>>")
            app.update()
            if (
                app.maps_list.curselection() == (0,)
                and str(app.serve_map_button.cget("state")) == "normal"
            ):
                return
            time.sleep(0.05)
        self.assertEqual(app.maps_list.curselection(), (0,))
        self.assertEqual(str(app.serve_map_button.cget("state")), "normal")

    def test_virtual_display_is_private_and_clipboard_is_local(self):
        self.assertIsNotNone(_GUI_DISPLAY)
        self.assertEqual(os.environ.get("DISPLAY"), _GUI_DISPLAY)
        self.assertNotEqual(_GUI_DISPLAY, ":0")
        if _ORIGINAL_DISPLAY and not _is_private_xvfb(_ORIGINAL_DISPLAY):
            self.assertNotEqual(_GUI_DISPLAY, _ORIGINAL_DISPLAY)
        root = tk.Tk()
        root.geometry("480x320+20+20")
        root.update_idletasks()
        root.update()
        try:
            self.assertTrue(root.winfo_viewable())
            self.assertGreaterEqual(root.winfo_width(), 400)
            self.assertGreaterEqual(root.winfo_screenwidth(), 1280)
            root.clipboard_clear()
            root.clipboard_append("private-clipboard-check")
            self.assertEqual(root.clipboard_get(), "private-clipboard-check")
        finally:
            root.destroy()

    def test_blank_image_fails_the_screenshot_assertion(self):
        # Proves the screenshot check rejects an undrawn window.
        assert Image is not None
        directory = Path(tempfile.mkdtemp(prefix="scprp-gui-blank-"))
        self.addCleanup(shutil.rmtree, directory, True)
        blank = directory / "blank.png"
        Image.new("RGB", (640, 480), (0, 0, 0)).save(blank)
        with self.assertRaises(AssertionError):
            assert_nontrivial_png(self, blank)

    def test_button_menu_selection_serve_reconvert_and_screenshot(self):
        served_addon = "-- headless served addon\nreturn true\n"
        fresh_addon = 'local u="headless-fresh-token"\nreturn true\n'
        fresh_entry = {
            **NODE_LIST_ENTRY,
            "id": "fresh-map-2",
            "name": "Fresh Map",
            "token": "fresh-map-token",
        }
        node = self.node = start_fake_node(
            maps=[dict(NODE_LIST_ENTRY)],
            addon_script=served_addon,
            jobs_status=202,
            job_steps=[
                {"state": "queued", "position": 1},
                {
                    "state": "done",
                    "result": {
                        "id": "fresh-map-2",
                        "token": "fresh-map-token",
                        "addon": fresh_addon,
                        "url": NODE_PUBLIC_URL,
                    },
                },
            ],
        )
        app = self._open_node_app(node)

        # Notebook tabs and the Settings button are real Tk interactions.
        app.notebook.select(2)
        app.update()
        self.assertEqual(app.notebook.index(app.notebook.select()), 2)
        self.assertIn("Maps", app.notebook.tab(2, "text"))
        app.settings_button.invoke()
        self._pump_until(
            app,
            lambda: any(
                isinstance(child, local_app.SettingsDialog)
                for child in app.winfo_children()
            ),
            timeout=8.0,
        )
        dialog = next(
            child
            for child in app.winfo_children()
            if isinstance(child, local_app.SettingsDialog)
        )
        dialog.destroy()
        app.update()

        # Selection plus a real button invoke for Serve.
        self._select_first(app)
        app.serve_map_button.invoke()
        self._pump_until(
            app,
            lambda: any(
                urlsplit(str(item["path"])).path == "/v1/addon"
                for item in node.requests
            ),
        )
        addon_requests = [
            item
            for item in node.requests
            if urlsplit(str(item["path"])).path == "/v1/addon"
        ]
        self.assertEqual(
            parse_qs(urlsplit(str(addon_requests[0]["path"])).query),
            {"id": ["node-map-1"], "remove_text": ["1"]},
        )
        self._pump_until(
            app,
            lambda: app.ready and served_addon in app.script_text.get("1.0", "end"),
        )

        # Unchecking sign text opts into the signs backend on the fresh job.
        app.remove_sign_text_var.set(False)
        node.maps = [dict(NODE_LIST_ENTRY), dict(fresh_entry)]
        self._select_first(app)
        self.assertEqual(str(app.reconvert_button.cget("state")), "normal")
        app.reconvert_button.invoke()
        self._pump_until(
            app,
            lambda: any(
                urlsplit(str(item["path"])).path == "/v1/jobs"
                and "fresh=1" in str(item["path"])
                for item in node.requests
            ),
        )
        fresh_posts = [
            item
            for item in node.requests
            if urlsplit(str(item["path"])).path == "/v1/jobs"
            and "fresh=1" in str(item["path"])
        ]
        self.assertIn("signs=1&remove_text=0", str(fresh_posts[0]["path"]))
        self.assertNotIn("remove_text=1", str(fresh_posts[0]["path"]))
        self._pump_until(app, lambda: bool(app.reconvert_addon))
        self.assertEqual(app.reconvert_map_id, "fresh-map-2")
        self.assertIn(fresh_addon, app.script_text.get("1.0", "end"))

        # Screenshot from the private display, with the app actually painted.
        shot_dir = Path(tempfile.mkdtemp(prefix="scprp-gui-shot-"))
        self.addCleanup(shutil.rmtree, shot_dir, True)
        shot = capture_gui_screenshot(app, shot_dir, "headless-interactions")
        size = assert_nontrivial_png(self, shot, app)
        SCREENSHOT_DIR.mkdir(parents=True, exist_ok=True)
        saved = SCREENSHOT_DIR / GUI_SCREENSHOT_NAME
        shutil.copyfile(shot, saved)
        print(
            f"[gui-screenshot] {saved} ({size[0]}x{size[1]} app region; "
            f"raw capture {shot})"
        )
        self.assertTrue(saved.stat().st_size > 1000)


if __name__ == "__main__":
    unittest.main()
