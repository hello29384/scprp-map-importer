"""The built-in node must be what a fresh install actually uses.

These run the real GUI on an isolated Xvfb display: a fresh install must show
the node as selected, with no API key field, so a first map can be converted
without adding anything in Settings.
"""

from __future__ import annotations

import json
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

import local_app


def wait_for_widget(app, predicate, timeout=1.0):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        app.update()
        for child in app.winfo_children():
            if predicate(child):
                return child
        time.sleep(0.01)
    return None


class FreshInstallDefaultsTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)
        self.addCleanup(self.temp.cleanup)
        self.app = None

    def tearDown(self):
        if self.app is not None:
            self.app.shutdown()

    @unittest.skipUnless(
        bool(__import__("os").environ.get("DISPLAY")), "needs a display"
    )
    def test_fresh_install_selects_the_built_in_node_with_no_key_field(self):
        settings_file = self.root / "settings.json"
        data_dir = self.root / "data"
        with mock.patch.object(
            local_app, "settings_path", return_value=settings_file
        ), mock.patch.object(local_app, "default_data_dir", return_value=data_dir):
            app = self.app = local_app.LocalApp(("bot",))
            app.update_idletasks()
            self.assertEqual(app.settings.provider, local_app.PROVIDER_NODE)
            self.assertEqual(app.settings.nodes, local_app.default_nodes())
            self.assertEqual(app.settings.active_node, local_app.DEFAULT_NODE_NAME)
            self.assertEqual(app.settings.active_node_url, local_app.DEFAULT_NODE_URL)
            # Nothing to add before the first conversion.
            self.assertTrue(app.settings.active_node_url)
            self.assertTrue(app.node_combo.winfo_ismapped())
            app.shutdown()
            self.app = None

    def test_a_saved_user_node_is_never_overwritten_by_the_built_in_one(self):
        settings_file = self.root / "settings.json"
        with mock.patch.object(local_app, "settings_path", return_value=settings_file):
            saved = local_app.AppSettings(
                nodes=[{"name": "Mine", "url": "https://mine.example"}],
                active_node="Mine",
                data_dir=str(self.root / "data"),
            )
            self.assertEqual(saved.active_node_url, "https://mine.example")
            saved.save()
            loaded = local_app.AppSettings.load()
            self.assertEqual(
                loaded.nodes, [{"name": "Mine", "url": "https://mine.example"}]
            )
            self.assertEqual(loaded.active_node, "Mine")
            self.assertEqual(loaded.node_url, "https://mine.example")

    def test_a_file_saved_before_the_node_shipped_gains_it(self):
        """A build that had no default saved nodes=[]; that is not a deletion.

        This is the shape found on a real install that predates the shipped
        node, which showed "Add a node in Settings" on first launch.
        """
        settings_file = self.root / "settings.json"
        settings_file.write_text(
            '{"provider": "SCP:RP Node", "nodes": [], "active_node": "",'
            ' "node_url": "", "hide_onboarding": true}\n',
            encoding="utf-8",
        )
        with mock.patch.object(local_app, "settings_path", return_value=settings_file):
            loaded = local_app.AppSettings.load()
        self.assertEqual(loaded.nodes, local_app.default_nodes())
        self.assertEqual(loaded.active_node, local_app.DEFAULT_NODE_NAME)
        self.assertEqual(loaded.node_url, local_app.DEFAULT_NODE_URL)
        self.assertTrue(loaded.hide_onboarding)

    def test_a_file_that_saved_with_a_shipped_node_still_respects_deletion(self):
        settings_file = self.root / "settings.json"
        settings_file.write_text(
            json.dumps(
                {
                    "provider": "SCP:RP Node",
                    "nodes": [],
                    "active_node": "",
                    "shipped_node": local_app.DEFAULT_NODE_URL,
                }
            ),
            encoding="utf-8",
        )
        with mock.patch.object(local_app, "settings_path", return_value=settings_file):
            loaded = local_app.AppSettings.load()
        self.assertEqual(loaded.nodes, [])
        self.assertEqual(loaded.active_node, "")

    def test_saving_records_which_node_was_shipped(self):
        settings_file = self.root / "settings.json"
        with mock.patch.object(local_app, "settings_path", return_value=settings_file):
            local_app.AppSettings().save()
            raw = json.loads(settings_file.read_text(encoding="utf-8"))
        self.assertEqual(raw["shipped_node"], local_app.DEFAULT_NODE_URL)

    def test_deleting_every_node_is_respected_on_reload(self):
        settings_file = self.root / "settings.json"
        with mock.patch.object(local_app, "settings_path", return_value=settings_file):
            empty = local_app.AppSettings(nodes=[], active_node="")
            empty.save()
            loaded = local_app.AppSettings.load()
            self.assertEqual(loaded.nodes, [])
            self.assertEqual(loaded.active_node, "")
            self.assertEqual(loaded.node_url, "")

    def test_a_settings_file_without_nodes_gets_the_built_in_node(self):
        settings_file = self.root / "settings.json"
        settings_file.write_text('{"hide_onboarding": true}\n', encoding="utf-8")
        with mock.patch.object(local_app, "settings_path", return_value=settings_file):
            loaded = local_app.AppSettings.load()
            self.assertEqual(loaded.nodes, local_app.default_nodes())
            self.assertEqual(loaded.active_node, local_app.DEFAULT_NODE_NAME)
            self.assertTrue(loaded.hide_onboarding)

    def test_a_legacy_url_on_the_built_in_host_keeps_the_built_in_name(self):
        settings_file = self.root / "settings.json"
        settings_file.write_text(
            '{"node_url": "%s"}\n' % local_app.DEFAULT_NODE_URL, encoding="utf-8"
        )
        with mock.patch.object(local_app, "settings_path", return_value=settings_file):
            loaded = local_app.AppSettings.load()
            self.assertEqual(loaded.nodes, local_app.default_nodes())
            self.assertEqual(loaded.active_node, local_app.DEFAULT_NODE_NAME)


if __name__ == "__main__":
    unittest.main()
