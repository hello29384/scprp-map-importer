#!/usr/bin/env python3
"""Desktop GUI entry point for the frozen release executables.

The one-file executables built by ``packaging/scprp-map-importer.spec`` start
here instead of at ``local_app.py`` itself. Two things matter for that:

* A module run as ``__main__`` has ``__package__ == ""``, which makes Python
  put that module's folder at the front of ``sys.path``. Inside a one-file
  build that folder is the temporary extraction directory, so a clean import
  of ``local_app`` keeps the frozen import rules intact.
* The bundled bot is unpacked as ``bot``/``bot.exe`` (renamed by the spec from
  the release asset name, e.g. ``bot-linux-amd64``), because that is the name
  ``local_app.find_bot`` looks for.

A source checkout keeps using ``python local_app.py`` (or a launcher); this
file is only the entry point of the bundled builds.
"""

import sys

import local_app

if __name__ == "__main__":
    raise SystemExit(local_app.main())
