# /// script
# requires-python = ">=3.11"
# dependencies = ["websockets==15.0.1"]
# ///
"""Exercise standalone tool output on an isolated local Codex App Server."""

import json
import os
import signal
import subprocess
import tempfile
import threading
import time
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from websockets.sync.client import unix_connect


class Provider(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if not self.server.requests:
            self.server.tools = {t.get("name") for t in body["tools"]}
        self.server.requests.append(body["input"])
        index = len(self.server.requests)
        # Hold the second user request open while the other client delivers.
        if index == 3:
            self.server.waiting.set()
            self.server.release.wait(15)
        item = {
            "type": "message",
            "id": f"msg_{index}",
            "role": "assistant",
            "content": [{"type": "output_text", "text": f"Reply {index}"}],
        }
        self.respond(index, item)

    def respond(self, index, item):
        response = {"id": f"resp_{index}", "status": "completed", "output": [item]}
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for event in [
            {"type": "response.created", "response": {"id": response["id"]}},
            {"type": "response.output_item.done", "output_index": 0, "item": item},
            {"type": "response.completed", "response": response},
        ]:
            self.wfile.write(f"data: {json.dumps(event)}\n\n".encode())


class Client:
    def __init__(self, socket, name, *, experimental=False):
        self.socket = socket
        self.seq = 0
        self.events = []
        self.call(
            "initialize",
            clientInfo={"name": name, "version": "0.1"},
            capabilities={"experimentalApi": experimental},
        )
        socket.send(json.dumps({"method": "initialized"}))

    def receive(self, *, timeout=15):
        message = json.loads(self.socket.recv(timeout=timeout))
        if "error" in message:
            raise RuntimeError(message["error"])
        if message.get("method") == "turn/completed":
            self.events.append(message["params"])
        return message

    def call(self, method, **params):
        self.seq += 1
        self.socket.send(
            json.dumps({"id": self.seq, "method": method, "params": params})
        )
        while True:
            message = self.receive()
            if message.get("id") == self.seq and "result" in message:
                return message["result"]

    def completed(self, thread_id, turn_id):
        while not self.events:
            self.receive()
        event = self.events.pop(0)
        assert event["threadId"] == thread_id and event["turn"]["id"] == turn_id, event
        assert event["turn"]["status"] == "completed", event


@contextmanager
def app_server(root, port, mode, *, prepare=None):
    home = root / ".codex"
    home.mkdir(exist_ok=True)
    sock = root / f"probe-{time.monotonic_ns()}.sock"
    (home / "config.toml").write_text(f"""
model = "gpt-5.4"
model_provider = "fixture"
[features]
code_mode = {str(mode).lower()}
[model_providers.fixture]
name = "Fixture"
base_url = "http://127.0.0.1:{port}/v1"
wire_api = "responses"
""")
    env = {"HOME": str(root), "CODEX_HOME": str(home), "PATH": os.environ["PATH"]}
    if prepare:
        prepare(env)
    proc = subprocess.Popen(
        ["codex", "app-server", "--listen", f"unix://{sock}"],
        cwd=root,
        env=env,
        start_new_session=True,
        stdin=subprocess.DEVNULL,
    )
    try:
        until = time.monotonic() + 15
        while not sock.is_socket():
            if proc.poll() is not None or time.monotonic() >= until:
                raise RuntimeError("App Server failed to start")
            time.sleep(0.05)
        yield str(sock), proc.pid
    finally:
        if proc.poll() is None:
            os.killpg(proc.pid, signal.SIGTERM)
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                os.killpg(proc.pid, signal.SIGKILL)
                proc.wait(timeout=5)


def job_result(root, thread):
    binary = Path(__file__).resolve().parents[1] / "target/debug/open-wake"
    jobs = root / "jobs"
    launch = subprocess.check_output(
        [
            binary,
            "run",
            "--json",
            "--thread",
            thread,
            "--job-dir",
            jobs,
            "--state-dir",
            root / "state",
            "--",
            "sh",
            "-c",
            "exit 42",
        ],
        cwd=root,
        env={"HOME": str(root), "PATH": os.environ["PATH"]},
        timeout=10,
    )
    job = json.loads(launch)["job_id"]
    result = jobs / job / "result.json"
    until = time.monotonic() + 5
    while not result.exists():
        if time.monotonic() >= until:
            raise TimeoutError("Missing job result")
        time.sleep(0.02)
    code = json.loads(result.read_text())["exit_code"]
    assert code == 42
    return f"{job} exit {code}"


def deliver(sender, thread, text):
    return sender.call(
        "turn/start",
        threadId=thread,
        input=[],
        toolOutput={"name": "open_wake", "output": text},
    )["turn"]["id"]


def outputs(items, kind):
    return [
        item["output"]
        for item in items
        if item["type"] == kind and item.get("name") == "open_wake"
    ]


def exercise(root, server, mode):
    with (
        app_server(root, server.server_port, mode) as (sock, _),
        unix_connect(sock) as first,
        unix_connect(sock) as second,
    ):
        owner = Client(first, "owner")
        sender = Client(second, "delivery")
        thread = owner.call(
            "thread/start", approvalPolicy="never", sandbox="read-only"
        )["thread"]["id"]

        def start(text):
            return owner.call(
                "turn/start", threadId=thread, input=[{"type": "text", "text": text}]
            )["turn"]["id"]

        initial = start("Initial request")
        owner.completed(thread, initial)
        assert ("exec" in server.tools) == ("wait" in server.tools) == mode
        report = job_result(root, thread)
        assert len(server.requests) == 1
        idle = deliver(sender, thread, report)
        assert idle != initial
        owner.completed(thread, idle)
        assert len(server.requests) == 2

        active = start("Second request")
        if not server.waiting.wait(10):
            raise TimeoutError("Provider did not receive the active request")
        try:
            queued = deliver(sender, thread, "job-b exit 0")
            assert queued == active
        finally:
            server.release.set()
        owner.completed(thread, active)
        assert len(server.requests) == 4

        replay = deliver(sender, thread, report)
        assert replay not in (initial, idle, active)
        owner.completed(thread, replay)
        assert len(server.requests) == 5
        expected = [
            [],
            [report],
            [report],
            [report, "job-b exit 0"],
            [report, "job-b exit 0", report],
        ]
        assert [
            outputs(items, "function_call_output") for items in server.requests
        ] == expected
        print("Idle delivery started a turn. Busy delivery stayed in the active turn.")
        print("Replaying the same output started another turn.")

    with (
        app_server(root, server.server_port, mode) as (sock, _),
        unix_connect(sock) as conn,
    ):
        sender = Client(conn, "recovery")
        try:
            deliver(sender, thread, "job-c exit 0")
        except RuntimeError as err:
            error = err.args[0]
            assert error["code"] == -32600 and "thread not found" in error["message"], (
                error
            )
        else:
            raise AssertionError("Unexpected delivery to an unloaded thread")
        resumed = sender.call("thread/resume", threadId=thread)
        assert resumed["thread"]["id"] == thread
        history = sender.call("thread/read", threadId=thread, includeTurns=True)[
            "thread"
        ]["turns"]
        assert [outputs(t["items"], "functionCallOutput") for t in history] == [
            [],
            [report],
            ["job-b exit 0"],
            [report],
        ]
        sender.completed(thread, deliver(sender, thread, "job-d exit 1"))
        assert len(server.requests) == 6
        assert outputs(server.requests[-1], "function_call_output") == expected[-1] + [
            "job-d exit 1"
        ]
        print("Restart required resume. History and subsequent delivery verified.")


@contextmanager
def local_provider(handler=Provider):
    with ThreadingHTTPServer(("127.0.0.1", 0), handler) as server:
        server.requests = []
        server.waiting = threading.Event()
        server.release = threading.Event()
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            yield server
        finally:
            server.shutdown()


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Run with assertions enabled")
    subprocess.run(["codex", "--version"], check=True)
    for mode in [False, True]:
        print("code mode", mode)
        with (
            tempfile.TemporaryDirectory(dir="/var/tmp") as tmp,
            local_provider() as server,
        ):
            exercise(Path(tmp), server, mode)
