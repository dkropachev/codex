import json
import os
from pathlib import Path
import tempfile
import tomllib
import unittest

from install_maestro_mcp import install


@unittest.skipUnless(os.name == "posix", "Linux/macOS installer")
class InstallTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="maestro install ")
        self.addCleanup(self.temp.cleanup)
        self.home = Path(self.temp.name) / "codex home"
        self.home.mkdir()
        self.maestro = Path(self.temp.name) / "maestro"
        self.maestro.write_text("#!/bin/sh\nexit 0\n")
        self.maestro.chmod(0o700)
        self.config = self.home / "config.toml"

    def test_fresh_install_uses_local_paths_and_copies_guard(self):
        environment = {"JAVA_HOME": "/some/jdk", "ANDROID_SDK_ROOT": "/some/sdk"}
        installed = install(self.home, str(self.maestro), 60, environment)
        result = tomllib.loads(self.config.read_text())["mcp_servers"]["maestro"]
        self.assertEqual(
            result["args"],
            [str(installed), "--idle-seconds", "60", "--", str(self.maestro), "mcp"],
        )
        self.assertEqual(result["env"], {**environment, "ANDROID_HOME": "/some/sdk"})
        self.assertEqual(
            installed.read_bytes(),
            Path(__file__).with_name("maestro_mcp.py").read_bytes(),
        )
        self.assertEqual(self.config.stat().st_mode & 0o777, 0o600)

    def test_repeat_preserves_configuration_and_private_backup(self):
        original = (
            '# user configuration\nmodel="test"\n[mcp_servers.maestro]\n'
            f'command={json.dumps(str(self.maestro))}\nargs=[\n "mcp",\n "--no-viewer",\n]\n'
            'enabled=false\n[mcp_servers.maestro.env]\nTOKEN="private"\nJAVA_HOME="/chosen/jdk"\n'
        )
        self.config.write_text(original)
        installed = install(self.home, None, 12, {"JAVA_HOME": "/other/jdk"})
        first = self.config.read_bytes()
        install(self.home, None, 12, {})
        self.assertEqual(self.config.read_bytes(), first)
        result = tomllib.loads(first.decode())
        server = result["mcp_servers"]["maestro"]
        self.assertEqual(
            server["env"], {"TOKEN": "private", "JAVA_HOME": "/chosen/jdk"}
        )
        self.assertFalse(server["enabled"])
        self.assertEqual(server["args"][-3:], [str(self.maestro), "mcp", "--no-viewer"])
        self.assertIn(b"# user configuration", first)
        backups = list(self.home.glob("config.toml.before-maestro-*"))
        self.assertEqual([p.read_text() for p in backups], [original])
        self.assertEqual(backups[0].stat().st_mode & 0o777, 0o600)
        self.assertTrue(installed.is_file())

    def test_quoted_table_and_unrelated_settings_are_preserved(self):
        original = '[mcp_servers."maestro"]\ncommand="old"\nargs=["mcp"]\ncwd="/work"\n[mcp_servers.other]\ncommand="other"\n'
        self.config.write_text(original)
        install(self.home, str(self.maestro), 60, {})
        result = tomllib.loads(self.config.read_text())
        self.assertEqual(result["mcp_servers"]["other"], {"command": "other"})
        self.assertEqual(result["mcp_servers"]["maestro"]["cwd"], "/work")

    def test_existing_bare_command_is_resolved_from_path(self):
        self.config.write_text(
            '[mcp_servers.maestro]\ncommand="maestro"\nargs=["mcp"]\n'
        )
        install(self.home, None, 60, {"PATH": str(self.maestro.parent)})
        result = tomllib.loads(self.config.read_text())["mcp_servers"]["maestro"]
        self.assertEqual(result["args"][-2:], [str(self.maestro), "mcp"])

    def test_invalid_or_remote_config_is_not_modified(self):
        for original in (
            "broken=[",
            '[mcp_servers.maestro]\nurl="https://example.test/mcp"\n',
        ):
            with self.subTest(original=original):
                self.config.write_text(original)
                with self.assertRaises(ValueError):
                    install(self.home, str(self.maestro), 60, {})
                self.assertEqual(self.config.read_text(), original)
                self.assertFalse((self.home / "tools").exists())

    def test_missing_executable_and_invalid_deadlines_do_not_write(self):
        for binary, idle in (
            ("/missing/maestro", 60),
            (str(self.maestro), 0),
            (str(self.maestro), float("nan")),
        ):
            with self.subTest(binary=binary, idle=idle):
                with self.assertRaises(ValueError):
                    install(self.home, binary, idle, {})
                self.assertFalse(self.config.exists())


if __name__ == "__main__":
    unittest.main()
