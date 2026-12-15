import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch
import xml.etree.ElementTree as ET

from pr_bazel_tests import PR_TESTS, dependency_map, direct_tests, read_map, selection


class BazelSelectionTests(unittest.TestCase):
    def setUp(self):
        core, tui, protocol, app_server_protocol = PR_TESTS
        self.protocol = "codex-rs/protocol/src/protocol.rs"
        self.fixture = "codex-rs/core/tests/fixtures/reply.json"
        graph = ET.fromstring(f"""
            <query>
              <rule name="{core}">
                <rule-input name="//codex-rs/core:generated"/>
                <rule-input name="//codex-rs/protocol:src/protocol.rs"/>
              </rule>
              <generated-file name="//codex-rs/core:generated"
                              generating-rule="//codex-rs/core:copy_fixture"/>
              <rule name="//codex-rs/core:copy_fixture">
                <rule-input name="//codex-rs/core:tests/fixtures/reply.json"/>
              </rule>
              <rule name="{tui}">
                <rule-input name="//codex-rs/protocol:src/protocol.rs"/>
              </rule>
              <rule name="{protocol}">
                <rule-input name="//codex-rs/protocol:src/protocol.rs"/>
              </rule>
              <rule name="{app_server_protocol}"/>
              <source-file name="//codex-rs/protocol:src/protocol.rs"/>
              <source-file name="//codex-rs/core:tests/fixtures/reply.json"/>
            </query>
        """)
        self.base = "a" * 40
        self.depmap = dependency_map(graph, self.base, {self.protocol, self.fixture})
        self.inputs = self.depmap["inputs"]

    def test_protocol_change_selects_downstream_tests(self):
        self.assertEqual(
            selection([("M", self.protocol)], self.inputs, None),
            ("selected", {test: {self.protocol} for test in PR_TESTS[:3]}, set()),
        )

    def test_declared_fixture_selects_its_consumer(self):
        self.assertEqual(
            selection([("M", self.fixture)], self.inputs, None),
            ("selected", {PR_TESTS[0]: {self.fixture}}, set()),
        )

    def test_only_allowlisted_docs_skip_bazel(self):
        self.assertEqual(
            selection([("M", "docs/config.md")], {}, "missing"), ("docs", {}, set())
        )
        mode, reasons, _ = selection(
            [("M", "codex-rs/core/assets/prompt.md")], self.inputs, None
        )
        self.assertEqual((mode, set(reasons)), ("fallback", set(PR_TESTS)))

    def test_missing_or_stale_map_runs_all_four_suites(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "map.json"
            missing = read_map(path, self.base)
            path.write_text(json.dumps(self.depmap))
            self.assertEqual(read_map(path, self.base), (self.inputs, None))
            stale = read_map(path, "b" * 40)

        for input_map, error in (missing, stale):
            self.assertIsNotNone(error)
            mode, reasons, fallback = selection(
                [("M", self.protocol)], input_map, error
            )
            self.assertEqual(
                (mode, set(reasons), fallback), ("fallback", set(PR_TESTS), {error})
            )

    def test_build_changes_and_added_or_deleted_inputs_fall_back(self):
        for status, path in (
            ("M", "codex-rs/core/BUILD.bazel"),
            ("M", ".github/workflows/blocking-ci.yml"),
            ("A", "codex-rs/protocol/src/added.rs"),
            ("D", self.fixture),
        ):
            with self.subTest(status=status, path=path):
                mode, reasons, _ = selection([(status, path)], self.inputs, None)
                self.assertEqual((mode, set(reasons)), ("fallback", set(PR_TESTS)))

    def test_package_tests_are_added_even_for_a_fallback(self):
        path = "codex-rs/cli/src/new.rs"
        target = "//codex-rs/cli:cli-unit-tests"
        mode, reasons, _ = selection([("A", path)], self.inputs, None)
        with patch(
            "pr_bazel_tests.query", return_value=(target + "\n").encode()
        ) as query:
            direct_tests(
                [("A", path)],
                [
                    path,
                    "codex-rs/Cargo.toml",
                    "codex-rs/cli/Cargo.toml",
                    "codex-rs/cli/BUILD.bazel",
                ],
                reasons,
            )
        self.assertIn("//codex-rs/cli:all", query.call_args.args[0])
        self.assertEqual((mode, set(reasons)), ("fallback", {*PR_TESTS, target}))


if __name__ == "__main__":
    unittest.main()
