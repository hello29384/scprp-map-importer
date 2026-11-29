"""PyInstaller runtime hook: make child programs use the system libraries.

See the spec's module docstring. A frozen app is started with the bundle's
libraries preferred (Linux: ``LD_LIBRARY_PATH``; Windows: ``SetDllDirectoryW``),
and children inherit that. ``local_app`` runs system programs, ``cloudflared``
and the bundled ``bot``, which are built against the system libraries, so the
preference must be undone first (PyInstaller's documented advice for launching
external programs). Nothing here touches ``sys.path``: doing so breaks the
bundle's own imports, which is why this hook only fixes the environment.
"""

import os
import sys

if sys.platform == "win32":
    import ctypes

    ctypes.windll.kernel32.SetDllDirectoryW(None)
else:
    _orig = os.environ.get("LD_LIBRARY_PATH_ORIG")
    if _orig is not None:
        os.environ["LD_LIBRARY_PATH"] = _orig
    else:
        os.environ.pop("LD_LIBRARY_PATH", None)
