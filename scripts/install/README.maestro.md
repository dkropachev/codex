# Optional Maestro MCP idle guard

On Linux and macOS, long-lived Codex sessions can retain a separate Maestro JVM
per MCP connection. The optional guard releases a JVM after 60 idle seconds while
keeping its lightweight stdio connection available. The next tool call initializes
a new JVM; keepalive pings and cached tool listings do not start one. Tool actions
are never replayed. Pending calls, server questions, and explicitly opened Maestro
viewers keep their JVM alive.

Install Python 3.11+, Maestro, a Java version supported by Maestro, and the Android
SDK used for local device tests. Then run from this checkout:

```sh
python3 scripts/install/install_maestro_mcp.py
```

The installer discovers Maestro from its existing configuration, `PATH`, or
`~/.maestro/bin/maestro`. Use `--maestro /path/to/maestro` for another installation.
Existing commands use the server's configured `PATH` and working directory;
an explicit `--maestro` override uses the installer's environment and directory.
It preserves existing environment values and captures `JAVA_HOME`, `ANDROID_HOME`,
and `ANDROID_SDK_ROOT` from the installation environment when missing. It also
checks the usual Linux and macOS Android SDK directories. Set those variables
before running it when Java or the SDK live elsewhere.

The guard is copied into `$CODEX_HOME/tools/maestro-mcp` (default `~/.codex`). Only
the local Maestro MCP command and arguments are replaced. Credentials, other
servers, working directories, and enablement stay intact. Repeating the same
installation is safe. Reload Maestro MCP in existing clients; existing JVMs are
not terminated. The Maestro installation itself is not modified.

Use `--idle-seconds 120` to choose another deadline, or `--codex-home PATH` to
configure another Codex home. A private `config.toml.before-maestro-*` copy is
created before configuration changes. For rollback, close or reload the MCP
connection and restore the Maestro table from that copy. Preserve subsequent
unrelated configuration edits.

Verify without a device or cloud credentials:

```sh
python3 -m unittest discover -s scripts/install -p 'test_maestro_*.py'
```

The tests cover idle teardown, fresh initialization, action outcomes after a
crash, long calls, viewer lifetime, disconnect cleanup, and repeat installation.
The existing installer CI runs them. The guard is an opt-in workaround for local
Maestro sessions; it does not change Codex's native session-retention behavior.
