# /// script
# requires-python = ">=3.11"
# dependencies = ["websockets==15.0.1"]
# ///
"""Observe a lost reply and an interrupted queued delivery without replay."""

import json
import sys
import tempfile
import threading
import time
from http.server import ThreadingHTTPServer
from pathlib import Path
from uuid import uuid4

sys.dont_write_bytecode = True

from app_server import Client, Provider, app_server, deliver, outputs, unix_connect


class Fixture(Provider):
    def do_POST(self):
        try:
            super().do_POST()
        except (BrokenPipeError, ConnectionResetError):
            # Interrupting request three can close the SSE response.
            if not self.server.release.is_set():
                raise


def send_once(sock, thread, marker, observer=None):
    """Discard the RPC reply. Optionally synchronize on another connection."""
    with unix_connect(sock) as conn:
        sender = Client(conn, "delivery")
        conn.send(
            json.dumps(
                {
                    "id": sender.seq + 1,
                    "method": "turn/start",
                    "params": {
                        "threadId": thread,
                        "input": [],
                        "toolOutput": {"name": "open_wake", "output": marker},
                    },
                }
            )
        )
        if observer:
            while True:
                event = observer.receive()
                if (
                    event.get("method") == "turn/started"
                    and event["params"]["threadId"] == thread
                ):
                    return event["params"]["turn"]["id"]


def exercise(sock, server, mode):
    with unix_connect(sock) as first:
        owner = Client(first, "owner")
        thread = owner.call(
            "thread/start", approvalPolicy="never", sandbox="read-only"
        )["thread"]["id"]

        def start(text):
            return owner.call(
                "turn/start", threadId=thread, input=[{"type": "text", "text": text}]
            )["turn"]["id"]

        def history():
            turns = reader.call("thread/read", threadId=thread, includeTurns=True)[
                "thread"
            ]["turns"]
            return [
                (t["status"], outputs(t["items"], "functionCallOutput")) for t in turns
            ]

        owner.completed(thread, start("Initial request"))
        assert ("exec" in server.tools) == ("wait" in server.tools) == mode
        lost = f"{uuid4()} exit 42"
        started = send_once(sock, thread, lost, owner)
        owner.completed(thread, started)
        with unix_connect(sock) as third:
            reader = Client(third, "recovery")
            known = [("completed", []), ("completed", [lost])]
            assert history() == known
            assert len(server.requests) == 2
            assert outputs(server.requests[1], "function_call_output") == [lost]
            print(
                "Discarded RPC reply after turn/started. Recovered one matching item without replay."
            )

            # The shared provider blocks the third model request until released.
            active = start("New work")
            if not server.waiting.wait(10):
                raise TimeoutError("Expected a held request")
            queued = f"{uuid4()} exit 0"
            try:
                accepted = deliver(reader, thread, queued)
                assert accepted == active
                assert history() == known + [("inProgress", [])]
                owner.call("turn/interrupt", threadId=thread, turnId=active)
                while not owner.events:
                    owner.receive()
                interrupted = owner.events.pop(0)
                assert interrupted["threadId"] == thread
                assert interrupted["turn"]["id"] == active
                assert interrupted["turn"]["status"] == "interrupted"
            finally:
                server.release.set()
            known.append(("interrupted", []))
            assert history() == known
            owner.completed(thread, start("Next request"))
            known.append(("completed", []))
            assert history() == known
            assert [outputs(r, "function_call_output") for r in server.requests] == [
                [],
                [lost],
                [lost],
                [lost],
            ]
            print(
                "Acknowledged queue item absent after interrupt, including next model request."
            )

            # No observer barrier. A negative snapshot cannot justify a replay.
            early = f"{uuid4()} exit 1"
            send_once(sock, thread, early)
            deadline = time.monotonic() + 1
            while True:
                seen = sum(items.count(early) for _, items in history())
                requests = sum(
                    outputs(r, "function_call_output").count(early)
                    for r in server.requests
                )
                if (seen and requests) or time.monotonic() >= deadline:
                    break
                time.sleep(0.05)
            print(f"Immediate close, 1s window: history={seen}, provider={requests}.")


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Run with assertions enabled")
    for mode in [False, True]:
        print("code mode", mode)
        with (
            tempfile.TemporaryDirectory(dir="/var/tmp") as tmp,
            ThreadingHTTPServer(("127.0.0.1", 0), Fixture) as server,
        ):
            server.requests = []
            server.waiting = threading.Event()
            server.release = threading.Event()
            threading.Thread(target=server.serve_forever, daemon=True).start()
            try:
                with app_server(Path(tmp), server.server_port, mode) as (sock, _):
                    exercise(sock, server, mode)
            finally:
                server.shutdown()
