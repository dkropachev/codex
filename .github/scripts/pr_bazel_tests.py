#!/usr/bin/env python3
"""Build an exact-revision input map and select native Linux PR tests."""

import argparse
from collections import defaultdict
import json
from pathlib import Path, PurePosixPath
import re
import subprocess
import xml.etree.ElementTree as ET


PR_TESTS = (
    "//codex-rs/core:core-all-test",
    "//codex-rs/tui:tui-unit-tests",
    "//codex-rs/protocol:protocol-unit-tests",
    "//codex-rs/app-server-protocol:app-server-protocol-unit-tests",
)
QUERY = ".github/scripts/run-bazel-query-ci.sh"
MAP_VERSION = 1
DOCS = re.compile(r"README\.md|docs/[a-zA-Z0-9_-]+\.md")
PACKAGE = re.compile(r"[a-zA-Z0-9_./+-]+")
BUILD_FILES = {
    "BUILD",
    "BUILD.bazel",
    "Cargo.toml",
    "Cargo.lock",
    "justfile",
    "rust-toolchain",
    "rust-toolchain.toml",
}


def git_paths(*args):
    output = subprocess.check_output(["git", args[0], "-z", *args[1:]])
    return (
        output.decode(errors="surrogateescape").rstrip("\0").split("\0")
        if output
        else []
    )


def query(expression, *options):
    return subprocess.check_output(
        [QUERY, "--loading_phase_threads=8", *options, "--", expression],
        timeout=300,
    )


def dependency_map(graph, sha, tracked):
    nodes = {node.attrib["name"]: node for node in graph}
    inputs = defaultdict(set)
    # Invert Bazel's dependency edges by recording each PR test that reaches
    # a tracked source, including sources of generated runtime inputs.
    for test in PR_TESTS:
        if test not in nodes:
            raise ValueError(f"Bazel query omitted {test}")
        seen = set()
        pending = [test]
        while pending:
            label = pending.pop()
            if label in seen or label not in nodes:
                continue
            seen.add(label)
            node = nodes[label]
            if node.tag == "source-file":
                path = label.removeprefix("//").replace(":", "/", 1).lstrip("/")
                if path in tracked:
                    inputs[path].add(test)
            elif node.tag == "generated-file":
                pending.append(node.attrib["generating-rule"])
            else:
                pending.extend(
                    edge.attrib["name"] for edge in node.findall("rule-input")
                )
    return {
        "version": MAP_VERSION,
        "sha": sha,
        "tests": list(PR_TESTS),
        "inputs": {path: sorted(tests) for path, tests in sorted(inputs.items())},
    }


def read_map(path, base):
    try:
        data = json.loads(path.read_text())
        if (
            data["version"] != MAP_VERSION
            or data["sha"] != base
            or data["tests"] != list(PR_TESTS)
        ):
            return {}, "stale dependency map"
        inputs = data["inputs"]
        if (
            not isinstance(inputs, dict)
            or not inputs
            or any(
                not isinstance(tests, list)
                or not tests
                or any(test not in PR_TESTS for test in tests)
                for tests in inputs.values()
            )
        ):
            raise ValueError("invalid test entries")
    except FileNotFoundError:
        return {}, "missing dependency map"
    except (OSError, ValueError, KeyError, TypeError):
        return {}, "invalid dependency map"
    return inputs, None


def selection(changes, inputs, map_error):
    reasons = defaultdict(set)
    fallback = set()
    code_changes = [
        (status, path) for status, path in changes if not DOCS.fullmatch(path)
    ]
    if not code_changes:
        return "docs", reasons, fallback

    if map_error:
        fallback.add(map_error)
    for status, path in code_changes:
        name = PurePosixPath(path).name
        if path.startswith((".github/", "bazel/", "scripts/", ".bazel")) or (
            name in BUILD_FILES or name.endswith((".bzl", ".bazel"))
        ):
            fallback.add(f"build or CI input: {path}")
        elif status != "M":
            fallback.add(f"{status}: {path}")
        elif path not in inputs and not map_error:
            fallback.add(f"unresolved input: {path}")
        else:
            for test in inputs.get(path, []):
                reasons[test].add(path)

    for test in PR_TESTS if fallback else ():
        reasons[test].add("broad fallback")
    return "fallback" if fallback else "selected", reasons, fallback


def direct_tests(changes, tracked, reasons):
    manifests = {PurePosixPath(p).parent for p in tracked if p.endswith("/Cargo.toml")}
    # The workspace manifest owns no crate. Other manifests get the nearest
    # Bazel test packages under them, stopping at nested Rust packages.
    manifests.discard(PurePosixPath("codex-rs"))

    def owner(path):
        return next(
            (parent for parent in PurePosixPath(path).parents if parent in manifests),
            None,
        )

    changed_crates = defaultdict(set)
    for _, path in changes:
        crate = owner(path)
        if crate is not None:
            changed_crates[crate].add(path)

    packages = {}
    for path in tracked:
        if PurePosixPath(path).name in {"BUILD.bazel", "BUILD"}:
            crate = owner(path)
            if crate in changed_crates:
                package = str(PurePosixPath(path).parent)
                if not PACKAGE.fullmatch(package):
                    raise ValueError(f"Cannot query Bazel package {package!r}")
                packages[package] = crate

    if packages:
        pattern = " ".join(f"//{package}:all" for package in sorted(packages))
        tests = query(
            f'kind(".*_test rule", set({pattern})) '
            f'except attr(tags, "[\\[ ,](manual|argument-comment-lint|cross-os)[, \\]]", set({pattern}))',
            "--output=label",
        )
        for test in tests.decode().splitlines():
            package = test.removeprefix("//").split(":")[0]
            reasons[test].update(
                f"direct Rust package: {path}"
                for path in changed_crates[packages[package]]
            )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    subcommands = parser.add_subparsers(dest="command", required=True)
    generate = subcommands.add_parser("generate")
    generate.add_argument("output", type=Path)
    check = subcommands.add_parser("docs-only")
    check.add_argument("--base", required=True)
    select = subcommands.add_parser("select")
    select.add_argument("--base", required=True)
    select.add_argument("--map", type=Path, required=True)
    select.add_argument("--targets", type=Path, required=True)
    select.add_argument("--summary", type=Path, required=True)
    args = parser.parse_args()

    if args.command == "generate":
        sha = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
        graph = ET.fromstring(query("//...:*", "--output=xml", "--noxml:line_numbers"))
        result = dependency_map(graph, sha, set(git_paths("ls-files")))
        args.output.write_text(json.dumps(result) + "\n")
        return

    diff = git_paths("diff", "--name-status", "--no-renames", args.base, "HEAD", "--")
    changes = list(zip(diff[::2], diff[1::2], strict=True))
    if args.command == "docs-only":
        print("true" if all(DOCS.fullmatch(path) for _, path in changes) else "false")
        return

    inputs, error = read_map(args.map, args.base)
    mode, reasons, fallback = selection(changes, inputs, error)
    if mode != "docs":
        direct_tests(changes, git_paths("ls-files"), reasons)

    # A text code block keeps arbitrary filenames from altering the summary.
    # JSON escaping also makes control characters and non-UTF-8 names visible.
    with args.summary.open("a") as summary:
        print(
            f"### Bazel test selection ({mode})\n\nBase `{args.base}`\n", file=summary
        )
        for title, lines in (
            (
                "Changed inputs",
                (f"{status} {json.dumps(path)}" for status, path in changes),
            ),
            ("Fallback reasons", (json.dumps(reason) for reason in sorted(fallback))),
            (
                "Selected test targets",
                (
                    f"{test} — {json.dumps(sorted(why))}"
                    for test, why in sorted(reasons.items())
                ),
            ),
        ):
            print(f"{title}\n\n````text", *lines, "````\n", sep="\n", file=summary)

    args.targets.write_text("".join(f"{test}\n" for test in sorted(reasons)))
    print(mode)


if __name__ == "__main__":
    main()
