#!/usr/bin/env python3
"""Install the optional Maestro MCP idle guard on Linux or macOS (Python 3.11+)."""

import argparse
import copy
import hashlib
import json
import math
import os
from pathlib import Path
import re
import shutil
import sys
import tempfile
import tomllib


def update_table(text, table, values):
    headers = list(re.finditer(r"(?m)^\[([^\[\]\n]+)\][ \t]*(?:#[^\n]*)?$", text))
    for index, header in enumerate(headers):
        if re.sub(r"[\s\"']", "", header[1]) == table:
            start = text.find("\n", header.end()) + 1
            if start == 0:
                text += "\n"
                start = len(text)
            end = headers[index + 1].start() if index + 1 < len(headers) else len(text)
            break
    else:
        text = text.rstrip() + f"\n\n[{table}]\n"
        start = end = len(text)
    body = text[start:end]
    for key, value in values.items():
        assignment = f"{key} = {json.dumps(value, ensure_ascii=False)}\n"
        match = re.search(rf"(?m)^[ \t]*{re.escape(key)}[ \t]*=", body)
        if match is None:
            body = body.rstrip() + "\n" + assignment
            continue
        stop = match.end()
        while True:
            stop = body.find("\n", stop)
            stop = len(body) if stop < 0 else stop + 1
            try:
                tomllib.loads("value = " + body[match.end() : stop])
                break
            except tomllib.TOMLDecodeError:
                if stop == len(body):
                    raise ValueError(f"Cannot safely edit {table}.{key}") from None
        body = body[: match.start()] + assignment + body[stop:]
    return text[:start] + body.rstrip("\r\n") + "\n\n" + text[end:]


def atomic_write(path, data, mode=0o600):
    path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as temporary:
        temporary_path = Path(temporary.name)
        try:
            temporary.write(data)
            temporary.flush()
            os.fsync(temporary.fileno())
            os.fchmod(temporary.fileno(), mode)
            os.replace(temporary_path, path)
        finally:
            temporary_path.unlink(missing_ok=True)


def install(codex_home, maestro, idle_seconds, environment):
    if not math.isfinite(idle_seconds) or idle_seconds <= 0:
        raise ValueError("Idle seconds must be finite and positive")
    config = (codex_home.expanduser() / "config.toml").resolve()
    before = config.read_bytes() if config.exists() else b""
    original = tomllib.loads(before.decode())
    current = original.get("mcp_servers", {}).get("maestro", {})
    if "url" in current:
        raise ValueError("Maestro is configured as a remote server; no changes made")
    arguments = current.get("args", ["mcp"])
    if not isinstance(arguments, list) or not all(
        isinstance(arg, str) for arg in arguments
    ):
        raise ValueError("Existing Maestro arguments must be an array of strings")
    working_directory = Path.cwd()
    search_path = environment.get("PATH", os.environ.get("PATH", os.defpath))
    if maestro is None:
        working_directory = (
            Path(current.get("cwd") or working_directory).expanduser().resolve()
        )
        search_path = current.get("env", {}).get("PATH", search_path)
    search_path = os.pathsep.join(
        str(working_directory / entry) for entry in search_path.split(os.pathsep)
    )
    if arguments and "--" in arguments and "maestro_mcp.py" in arguments[0]:
        backend = arguments[arguments.index("--") + 1 :]
    elif Path(current.get("command", "")).name == "maestro":
        backend = [current["command"], *arguments]
    else:
        backend = [
            shutil.which("maestro", path=search_path)
            or str(Path.home() / ".maestro/bin/maestro"),
            "mcp",
        ]
    selected_binary = maestro or backend[0]
    binary = Path(selected_binary).expanduser()
    if not os.path.dirname(selected_binary):
        binary = Path(shutil.which(str(binary), path=search_path) or binary)
    binary = (working_directory / binary).resolve()
    if not binary.is_file() or not os.access(binary, os.X_OK):
        raise ValueError(
            "Maestro executable not found; install Maestro or pass --maestro PATH"
        )
    backend[0] = str(binary)
    installed = config.parent / "tools/maestro-mcp/maestro_mcp.py"
    fields = {
        "command": str(Path(sys.executable).resolve()),
        "args": [str(installed), "--idle-seconds", str(idle_seconds), "--", *backend],
    }
    environment_fields = {}
    for key in ("JAVA_HOME", "ANDROID_HOME", "ANDROID_SDK_ROOT"):
        if key not in current.get("env", {}) and environment.get(key):
            environment_fields[key] = environment[key]
    sdk = next(
        (
            p
            for p in (Path.home() / "Android/Sdk", Path.home() / "Library/Android/sdk")
            if (p / "platform-tools").is_dir()
        ),
        None,
    )
    for key in ("ANDROID_HOME", "ANDROID_SDK_ROOT"):
        selected = current.get("env", {}).get(key) or environment_fields.get(key)
        other = "ANDROID_HOME" if key == "ANDROID_SDK_ROOT" else "ANDROID_SDK_ROOT"
        selected = (
            selected
            or current.get("env", {}).get(other)
            or environment_fields.get(other)
            or sdk
        )
        if key not in current.get("env", {}) and selected:
            environment_fields[key] = str(selected)
    updated = update_table(before.decode(), "mcp_servers.maestro", fields)
    if environment_fields:
        updated = update_table(updated, "mcp_servers.maestro.env", environment_fields)
    expected = copy.deepcopy(original)
    target = expected.setdefault("mcp_servers", {}).setdefault("maestro", {})
    target.update(fields)
    if environment_fields:
        target.setdefault("env", {}).update(environment_fields)
    if tomllib.loads(updated) != expected:
        raise ValueError("Unsupported TOML layout; configuration left unchanged")
    atomic_write(installed, Path(__file__).with_name("maestro_mcp.py").read_bytes())
    if updated.encode() != before:
        if before:
            backup = config.with_name(
                "config.toml.before-maestro-" + hashlib.sha256(before).hexdigest()[:12]
            )
            if not backup.exists():
                atomic_write(backup, before)
        if (config.read_bytes() if config.exists() else b"") != before:
            raise ValueError(
                "Configuration changed during installation; rerun to reconcile"
            )
        atomic_write(
            config,
            updated.encode(),
            config.stat().st_mode & 0o777 if config.exists() else 0o600,
        )
    return installed


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--codex-home",
        type=Path,
        default=Path(os.environ.get("CODEX_HOME", Path.home() / ".codex")),
    )
    parser.add_argument(
        "--maestro",
        help="Maestro executable; otherwise use existing config, PATH, or ~/.maestro/bin",
    )
    parser.add_argument("--idle-seconds", type=float, default=60)
    args = parser.parse_args()
    if os.name != "posix":
        parser.error("The Maestro idle guard requires Linux or macOS")
    try:
        installed = install(
            args.codex_home, args.maestro, args.idle_seconds, os.environ
        )
    except (OSError, ValueError) as error:
        parser.exit(1, f"Installation failed: {error}\n")
    print(f"Installed Maestro MCP idle guard: {installed}")
    print(
        "Reload Maestro MCP in existing clients to use it; new sessions use it automatically."
    )


if __name__ == "__main__":
    main()
