"""Black-box tests for the actual stdio bridge and child process lifetime."""

import asyncio
import json
import os
from pathlib import Path
import signal
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from maestro_mcp import Bridge


BRIDGE = Path(__file__).with_name("maestro_mcp.py")
FAKE = r"""
import json, os, signal, sys, time
ledger = sys.argv[1]
linger = False
def record(event):
    with open(ledger, "a") as f:
        f.write(json.dumps({"pid": os.getpid(), **event}) + "\n")
def emit(message):
    print(json.dumps({"jsonrpc": "2.0", **message}), flush=True)
record({"event": "start"})
for line in sys.stdin:
    m = json.loads(line)
    method = m.get("method")
    record({"event": method or "response", "id": m.get("id")})
    if "id" not in m:
        continue
    if method == "initialize":
        result = {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}},
                  "serverInfo": {"name": "fake", "version": "1"}}
    elif method == "tools/list":
        result = {"tools": [{"name": "probe", "inputSchema": {"type": "object"}}]}
    elif method == "tools/call":
        name = m["params"]["name"]
        if name == "crash":
            os._exit(9)
        if name == "slow":
            time.sleep(0.65)
        if name == "linger":
            linger = True
            def terminate(signum, frame):
                record({"event": "terminated"})
                sys.exit(0)
            signal.signal(signal.SIGTERM, terminate)
        if name == "ask":
            emit({"id": "server-ask", "method": "elicitation/create", "params": {}})
            answer = json.loads(sys.stdin.readline())
            record({"event": "answer", "id": answer["id"]})
        result = {"content": [{"type": "text", "text": name}]}
    elif method is None:
        continue
    else:
        result = {}
    emit({"id": m["id"], "result": result})
record({"event": "eof"})
if linger:
    time.sleep(60)
"""


def process_exists(pid):
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False


@unittest.skipIf(sys.platform == "win32", "POSIX process groups and pipe transports")
class LifecycleTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.directory = tempfile.TemporaryDirectory(prefix="maestro-guard-test-")
        self.addCleanup(self.directory.cleanup)
        root = Path(self.directory.name)
        self.ledger = root / "ledger.jsonl"
        fake = root / "fake.py"
        fake.write_text(FAKE)
        self.process = await asyncio.create_subprocess_exec(
            sys.executable,
            str(BRIDGE),
            "--idle-seconds",
            "0.2",
            "--",
            sys.executable,
            str(fake),
            str(self.ledger),
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
        )
        self.addAsyncCleanup(self.cleanup_process)
        await self.send(
            {
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "clientInfo": {"name": "test", "version": "1"},
                },
            }
        )
        await self.receive(1)
        await self.send({"method": "notifications/initialized"})

    async def cleanup_process(self):
        if self.process.returncode is None:
            self.process.stdin.close()
            try:
                await asyncio.wait_for(self.process.wait(), 5)
            except asyncio.TimeoutError:
                self.process.kill()
                await self.process.wait()
        errors = (await self.process.stderr.read()).decode()
        self.assertNotIn("Traceback", errors)
        for pid in self.started():
            self.assertFalse(process_exists(pid), f"child {pid} leaked")

    def events(self):
        if not self.ledger.exists():
            return []
        return [json.loads(line) for line in self.ledger.read_text().splitlines()]

    def started(self):
        return [event["pid"] for event in self.events() if event["event"] == "start"]

    async def send(self, message):
        self.process.stdin.write(
            json.dumps({"jsonrpc": "2.0", **message}).encode() + b"\n"
        )
        await self.process.stdin.drain()

    async def receive(self, expected_id):
        line = await asyncio.wait_for(self.process.stdout.readline(), 5)
        self.assertTrue(line, "bridge closed unexpectedly")
        message = json.loads(line)
        self.assertEqual(message["id"], expected_id)
        return message

    async def wait_for_idle(self):
        for _ in range(100):
            if self.started() and all(
                not process_exists(pid) for pid in self.started()
            ):
                return
            await asyncio.sleep(0.02)
        self.fail("idle server was not reaped")

    async def call(self, request_id, name):
        await self.send(
            {"id": request_id, "method": "tools/call", "params": {"name": name}}
        )
        return await self.receive(request_id)

    async def test_idle_releases_process_and_cached_catalog_stays_available(self):
        await self.send({"id": 2, "method": "tools/list", "params": {}})
        first = await self.receive(2)
        await self.wait_for_idle()
        self.assertIsNone(self.process.returncode)
        await self.send({"id": 3, "method": "tools/list", "params": {}})
        self.assertEqual((await self.receive(3))["result"], first["result"])
        self.assertEqual(len(self.started()), 1)

    async def test_next_call_restarts_and_reinitializes_without_replaying_tool(self):
        await self.call(2, "first")
        await self.wait_for_idle()
        response = await self.call(3, "second")
        self.assertEqual(response["result"]["content"][0]["text"], "second")
        calls = [event for event in self.events() if event["event"] == "tools/call"]
        self.assertEqual([event["id"] for event in calls], [2, 3])
        for pid in self.started():
            methods = [e["event"] for e in self.events() if e["pid"] == pid]
            self.assertEqual(
                methods[:3], ["start", "initialize", "notifications/initialized"]
            )
        self.assertEqual(len(self.started()), 2)

    async def test_long_running_tool_is_not_terminated_at_idle_deadline(self):
        response = await self.call(2, "slow")
        self.assertIn("result", response)
        self.assertEqual(len(self.started()), 1)
        await self.wait_for_idle()

    async def test_server_request_waits_for_client_answer(self):
        await self.send({"id": 2, "method": "tools/call", "params": {"name": "ask"}})
        question = await self.receive("server-ask")
        self.assertEqual(question["method"], "elicitation/create")
        await asyncio.sleep(0.45)
        self.assertTrue(process_exists(self.started()[0]))
        await self.send({"id": "server-ask", "result": {"action": "accept"}})
        self.assertIn("result", await self.receive(2))

    async def test_crashed_action_is_reported_once_and_never_retried(self):
        response = await self.call(2, "crash")
        self.assertIn("not retried", response["error"]["message"])
        self.assertIn("result", await self.call(3, "recover"))
        calls = [
            event["id"] for event in self.events() if event["event"] == "tools/call"
        ]
        self.assertEqual(calls, [2, 3])

    async def test_client_eof_cleans_up_child(self):
        self.process.stdin.close()
        await asyncio.wait_for(self.process.wait(), 5)
        self.assertEqual(self.process.returncode, 0)

    async def test_signal_cleans_up_child(self):
        self.process.send_signal(signal.SIGTERM)
        await asyncio.wait_for(self.process.wait(), 5)
        self.assertEqual(self.process.returncode, 0)

    async def test_signals_during_idle_shutdown_complete_child_cleanup(self):
        await self.call(2, "linger")
        for _ in range(100):
            if any(event["event"] == "eof" for event in self.events()):
                break
            await asyncio.sleep(0.02)
        else:
            self.fail("idle shutdown did not close child stdin")
        self.process.send_signal(signal.SIGTERM)
        await asyncio.sleep(0.05)
        if self.process.returncode is None:
            self.process.send_signal(signal.SIGINT)
        await asyncio.wait_for(self.process.wait(), 5)
        self.assertEqual(self.process.returncode, 0)
        self.assertIn("terminated", [event["event"] for event in self.events()])

    async def test_keepalive_does_not_keep_idle_jvm_alive(self):
        for request_id in range(2, 8):
            await self.send({"id": request_id, "method": "ping"})
            self.assertEqual((await self.receive(request_id))["result"], {})
            await asyncio.sleep(0.06)
        await self.wait_for_idle()
        self.assertEqual(len(self.started()), 1)

    async def test_request_ids_can_be_reused_after_response(self):
        self.assertIn("result", await self.call(1, "reuse-initialize-id"))
        await self.wait_for_idle()
        self.assertIn("result", await self.call(1, "reuse-after-restart"))

    async def test_explicit_viewer_stays_alive_for_its_returned_url(self):
        self.assertIn("result", await self.call(2, "open_maestro_viewer"))
        await asyncio.sleep(0.45)
        self.assertTrue(process_exists(self.started()[0]))


@unittest.skipIf(sys.platform == "win32", "POSIX process groups and pipe transports")
class FinalizerTests(unittest.IsolatedAsyncioTestCase):
    async def test_repeated_cancellation_during_input_cleanup_reaps_child(self):
        bridge = Bridge([sys.executable, "-c", "import sys; sys.stdin.read()"], 60)
        await bridge.start(reconnect=False)
        self.addAsyncCleanup(bridge.stop)
        child = bridge.child
        client_ready = asyncio.Event()
        input_cleanup = asyncio.Event()
        release_input = asyncio.Event()
        original_read = bridge.read

        async def delayed_read(reader, source, generation):
            if source != "client":
                return await original_read(reader, source, generation)
            client_ready.set()
            try:
                await asyncio.Event().wait()
            finally:
                input_cleanup.set()
                await release_input.wait()

        bridge.read = delayed_read
        read_fd, write_fd = os.pipe()
        self.addCleanup(os.close, write_fd)
        pipe = os.fdopen(read_fd, "rb", buffering=0)
        self.addCleanup(pipe.close)
        with patch("sys.stdin", SimpleNamespace(buffer=pipe)):
            running = asyncio.create_task(bridge.run())
            try:
                await asyncio.wait_for(client_ready.wait(), 5)
                running.cancel()
                await asyncio.wait_for(input_cleanup.wait(), 5)
                running.cancel()
                await asyncio.sleep(0)
                release_input.set()
                with self.assertRaises(asyncio.CancelledError):
                    await asyncio.wait_for(running, 5)
            finally:
                release_input.set()
                if not running.done():
                    running.cancel()
                await asyncio.gather(running, return_exceptions=True)
        self.assertIsNotNone(child.returncode, "shutdown left the backend running")
        self.assertIsNone(bridge.child)


if __name__ == "__main__":
    unittest.main()
