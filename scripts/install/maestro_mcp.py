#!/usr/bin/env python3
"""Release idle Maestro JVMs without closing Codex's MCP stdio connection."""

import argparse
import asyncio
import json
import math
import os
import signal
import sys
import time


async def complete_cleanup(operation):
    cleanup = asyncio.create_task(operation)
    cancelled = False
    while not cleanup.done():
        try:
            await asyncio.shield(cleanup)
        except asyncio.CancelledError:
            # Retain ownership until cleanup finishes, even across repeated signals.
            cancelled = True
    cleanup.result()
    if cancelled:
        raise asyncio.CancelledError


class Bridge:
    def __init__(self, command, idle_seconds):
        self.command = command
        self.idle_seconds = idle_seconds
        self.events = asyncio.Queue(maxsize=128)
        self.child = None
        self.generation = 0
        self.reader_task = None
        self.initialize = None
        self.initialize_result = None
        self.initialize_request_id = None
        self.initialized = False
        self.restarting = False
        self.queued = []
        self.pending_client = set()
        self.pending_server = set()
        self.catalogs = {}
        self.catalog_requests = {}
        self.tool_requests = {}
        self.viewer_opened = False
        self.last_activity = time.monotonic()

    def output(self, message):
        sys.stdout.buffer.write(
            json.dumps(message, separators=(",", ":")).encode() + b"\n"
        )
        sys.stdout.buffer.flush()

    async def read(self, reader, source, generation):
        try:
            while line := await reader.readline():
                message = json.loads(line)
                await self.events.put((source, generation, message))
        except asyncio.CancelledError:
            return
        except (ValueError, OSError) as error:
            print(f"maestro-mcp: {source} stream failed: {error}", file=sys.stderr)
        await self.events.put((source, generation, None))

    async def write(self, message):
        self.child.stdin.write(json.dumps(message).encode() + b"\n")
        await self.child.stdin.drain()

    async def start(self, reconnect):
        self.generation += 1
        environment = os.environ.copy()
        environment["MAESTRO_MCP_LIFECYCLE_CHILD"] = "1"
        self.child = await asyncio.create_subprocess_exec(
            *self.command,
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
            stderr=None,
            env=environment,
            start_new_session=True,
            limit=64 * 1024 * 1024,
        )
        self.reader_task = asyncio.create_task(
            self.read(self.child.stdout, "server", self.generation)
        )
        self.restarting = reconnect
        if reconnect:
            initialize = dict(self.initialize)
            initialize["id"] = f"maestro-lifecycle-initialize-{self.generation}"
            await self.write(initialize)

    async def stop(self):
        child, self.child = self.child, None
        if child is None:
            return
        self.restarting = False
        self.viewer_opened = False
        reader_task, self.reader_task = self.reader_task, None
        await complete_cleanup(self.reap(child, reader_task))

    async def reap(self, child, reader_task):
        if reader_task:
            reader_task.cancel()
            await asyncio.gather(reader_task, return_exceptions=True)
        # EOF is Maestro's normal shutdown path. Bound cleanup if its JVM hangs.
        child.stdin.close()
        try:
            await asyncio.wait_for(child.wait(), timeout=2)
        except asyncio.TimeoutError:
            try:
                os.killpg(child.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            try:
                await asyncio.wait_for(child.wait(), timeout=2)
            except asyncio.TimeoutError:
                try:
                    os.killpg(child.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                await child.wait()

    async def failed(self, reason):
        # A tool may have changed the device before a crash. Never retry it.
        for request_id in self.pending_client:
            self.output(
                {
                    "jsonrpc": "2.0",
                    "id": request_id,
                    "error": {
                        "code": -32603,
                        "message": reason + "; request was not retried",
                    },
                }
            )
        self.pending_client.clear()
        self.pending_server.clear()
        self.catalog_requests.clear()
        self.tool_requests.clear()
        self.queued.clear()
        await self.stop()

    async def client_message(self, message):
        method = message.get("method")
        request_id = message.get("id")
        if method == "ping" and self.initialized:
            self.output({"jsonrpc": "2.0", "id": request_id, "result": {}})
            return
        catalog_key = json.dumps(message.get("params", {}), sort_keys=True)
        if (
            method == "tools/list"
            and self.child is None
            and catalog_key in self.catalogs
        ):
            self.output(
                {
                    "jsonrpc": "2.0",
                    "id": request_id,
                    "result": self.catalogs[catalog_key],
                }
            )
            return
        if method == "initialize":
            self.initialize = message
            self.initialize_request_id = request_id
        elif method == "notifications/initialized":
            self.initialized = True
        if method is not None and request_id is not None:
            self.pending_client.add(request_id)
            if method == "tools/list":
                self.catalog_requests[request_id] = catalog_key
            elif method == "tools/call":
                self.tool_requests[request_id] = message.get("params", {}).get("name")
        elif method is None and request_id is not None:
            self.pending_server.discard(request_id)
        # A cancellation after its response cannot affect a stopped JVM.
        if self.child is None and method == "notifications/cancelled":
            return
        self.last_activity = time.monotonic()
        if self.child is None:
            await self.start(reconnect=self.initialize_result is not None)
        if self.restarting:
            self.queued.append(message)
        else:
            await self.write(message)

    async def server_message(self, message):
        self.last_activity = time.monotonic()
        request_id = message.get("id")
        if (
            self.restarting
            and request_id == f"maestro-lifecycle-initialize-{self.generation}"
        ):
            result = message.get("result")
            if result != self.initialize_result:
                await self.failed(
                    "Maestro initialization changed; reconnect this MCP server"
                )
                return
            await self.write({"jsonrpc": "2.0", "method": "notifications/initialized"})
            self.restarting = False
            queued, self.queued = self.queued, []
            for pending in queued:
                await self.write(pending)
            return
        if "method" in message:
            if request_id is not None:
                self.pending_server.add(request_id)
            if message["method"] == "notifications/tools/list_changed":
                self.catalogs.clear()
        elif request_id is not None:
            self.pending_client.discard(request_id)
            if request_id == self.initialize_request_id:
                self.initialize_result = message.get("result")
                self.initialize_request_id = None
            catalog_key = self.catalog_requests.pop(request_id, None)
            if catalog_key is not None and "result" in message:
                self.catalogs[catalog_key] = message["result"]
            tool = self.tool_requests.pop(request_id, None)
            if (
                tool == "open_maestro_viewer"
                and "result" in message
                and not message["result"].get("isError")
            ):
                # Its returned URL is a persistent resource hosted in this JVM.
                self.viewer_opened = True
        self.output(message)

    async def run(self):
        reader = asyncio.StreamReader(limit=64 * 1024 * 1024)
        transport, _ = await asyncio.get_running_loop().connect_read_pipe(
            lambda: asyncio.StreamReaderProtocol(reader), sys.stdin.buffer
        )
        input_task = asyncio.create_task(self.read(reader, "client", 0))
        try:
            while True:
                timeout = None
                if (
                    self.child
                    and self.initialized
                    and not self.viewer_opened
                    and not self.pending_client
                    and not self.pending_server
                ):
                    timeout = max(
                        0, self.last_activity + self.idle_seconds - time.monotonic()
                    )
                try:
                    source, generation, message = await asyncio.wait_for(
                        self.events.get(), timeout
                    )
                except asyncio.TimeoutError:
                    await self.stop()
                    continue
                if source == "client" and message is None:
                    return
                if source == "server" and (
                    generation != self.generation or self.child is None
                ):
                    continue
                try:
                    if source == "client":
                        await self.client_message(message)
                    elif message is None:
                        await self.failed(
                            "Maestro exited; any in-flight action outcome is unknown"
                        )
                    else:
                        await self.server_message(message)
                except (OSError, BrokenPipeError) as error:
                    await self.failed(
                        f"Maestro transport failed ({error}); action outcome may be unknown"
                    )
        finally:
            await complete_cleanup(self.close(input_task, transport))

    async def close(self, input_task, transport):
        input_task.cancel()
        await asyncio.gather(input_task, return_exceptions=True)
        transport.close()
        await self.stop()


async def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--idle-seconds", type=float, default=60)
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    if not math.isfinite(args.idle_seconds) or args.idle_seconds <= 0:
        parser.error("--idle-seconds must be finite and positive")
    command = args.command
    if command[:1] == ["--"]:
        command = command[1:]
    if not command:
        command = ["mcp"]
    if command[:1] == ["mcp"]:
        command = [os.path.expanduser("~/.maestro/bin/maestro"), *command]
    bridge = Bridge(command, args.idle_seconds)
    task = asyncio.create_task(bridge.run())
    loop = asyncio.get_running_loop()
    for sig in (signal.SIGTERM, signal.SIGINT):
        loop.add_signal_handler(sig, task.cancel)
    try:
        await task
    except asyncio.CancelledError:
        pass


if __name__ == "__main__":
    asyncio.run(main())
