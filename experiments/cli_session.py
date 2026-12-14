# /// script
# requires-python = ">=3.11"
# dependencies = ["websockets==15.0.1"]
# ///
"""Linux experiment with a disposable interactive CLI and local model fixture."""

import json
import os
import pty
import select
import shlex
import signal
import subprocess
import sys
import tempfile
import termios
import threading
import time
from contextlib import contextmanager, suppress
from http.server import ThreadingHTTPServer
from pathlib import Path

sys.dont_write_bytecode = True

from app_server import Client, Provider, deliver, outputs, unix_connect

BINARY = Path(__file__).resolve().parents[1] / "target/debug/open-wake"
CONTROL = "app-server-control/app-server-control.sock"


def command(case):
    # Compare identical jobs with and without a still-running tool process.
    script = f"""
echo started
stat -L "$CODEX_HOME/{CONTROL}" >/dev/null && echo visible
sleep 1
echo finished
exit 42
"""
    run = shlex.join(
        [
            str(BINARY),
            "run",
            "--json",
            "--job-dir",
            "jobs",
            "--state-dir",
            "state",
            "--",
            "sh",
            "-c",
            script,
        ]
    )
    return f"set -e; mkdir {case}; cd {case}; {run}; echo RUN_OK" + (
        "; sleep 2" if case == "held" else ""
    )


class CliFixture(Provider):
    def do_POST(self):
        data = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        tools = {t.get("name") for t in data["tools"]}
        # Codex can request a thread title separately.
        if not tools:
            self.respond(0, self.message(0, "Test title"))
            return
        self.server.requests.append(data["input"])
        index = len(self.server.requests)
        action = self.action(index)
        if action:
            name, params = action
            args = json.dumps(params)
            if "exec" in tools:
                item = {
                    "type": "custom_tool_call",
                    "name": "exec",
                    "id": f"ctc_{index}",
                    "call_id": f"call_{index}",
                    "input": f"text(await tools.{name}({args}))",
                }
            else:
                item = {
                    "type": "function_call",
                    "name": name,
                    "id": f"fc_{index}",
                    "call_id": f"call_{index}",
                    "arguments": args,
                }
            self.server.method = item["name"]
        else:
            item = self.message(index, f"FIXTURE_{index}_DONE")
        self.respond(index, item)

    def action(self, index):
        if index <= 2:
            return "exec_command", {
                "cmd": command("detached" if index == 1 else "held")
            }
        return None

    @staticmethod
    def message(index, text):
        return {
            "type": "message",
            "id": f"msg_{index}",
            "role": "assistant",
            "content": [{"type": "output_text", "text": text}],
        }


def await_screen(master, index):
    deadline = time.monotonic() + 20
    output = b""
    while time.monotonic() < deadline:
        if select.select([master], [], [], 0.1)[0]:
            output += os.read(master, 65536)
            if b"\x1b[6n" in output:
                # The terminal emulates a cursor position report only.
                os.write(master, b"\x1b[1;1R")
                output = output.replace(b"\x1b[6n", b"")
            if f"FIXTURE_{index}_DONE".encode() in output:
                return
    raise TimeoutError(f"Missing reply {index} on the CLI screen")


def stop_helpers(home):
    # The detached updater can outlive 'daemon stop'. Only stop this fixture's
    # private binary, holding a pidfd across identity verification and signal.
    for file in ("daemon-updater.pid", "daemon.pid"):
        try:
            pid = json.loads((home / "app-server-daemon" / file).read_text())["pid"]
            with os.fdopen(os.pidfd_open(pid), "rb", buffering=0) as fd:
                exe = Path(f"/proc/{pid}/exe").readlink()
                if exe.is_relative_to(home / "packages/app-server-daemon/releases"):
                    signal.pidfd_send_signal(fd.fileno(), signal.SIGTERM)
        except (FileNotFoundError, ProcessLookupError):
            pass


@contextmanager
def environment(root, server, mode):
    home = root / ".codex"
    work = root / "work"
    home.mkdir()
    work.mkdir()
    (home / "config.toml").write_text(f"""
model = "gpt-5.4"
model_provider = "fixture"
approval_policy = "never"
sandbox_mode = "workspace-write"
check_for_update_on_startup = false
[projects."{work}"]
trust_level = "trusted"
[features]
code_mode = {str(mode).lower()}
daemon_updates = false
[model_providers.fixture]
name = "Fixture"
base_url = "http://127.0.0.1:{server.server_port}/v1"
wire_api = "responses"
""")
    env = {
        "PATH": os.environ["PATH"],
        "HOME": str(root),
        "CODEX_HOME": str(home),
        "TERM": "xterm-256color",
        "LANG": "C.UTF-8",
        "SHELL": "/bin/bash",
    }
    try:
        yield env, work
    finally:
        try:
            if (home / CONTROL).is_socket():
                subprocess.run(
                    ["codex", "app-server", "daemon", "stop"],
                    cwd=work,
                    env=env,
                    timeout=12,
                    capture_output=True,
                    check=True,
                )
        finally:
            stop_helpers(home)


@contextmanager
def terminal(env, work, *args):
    master, slave = pty.openpty()
    try:
        termios.tcsetwinsize(slave, (40, 130))
        try:
            proc = subprocess.Popen(
                ["codex", "--no-alt-screen", *args],
                cwd=work,
                env=env,
                stdin=slave,
                stdout=slave,
                stderr=slave,
                start_new_session=True,
            )
        finally:
            os.close(slave)
        try:
            yield master
        finally:
            if proc.poll() is None:
                with suppress(ProcessLookupError):
                    os.killpg(proc.pid, signal.SIGTERM)
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    with suppress(ProcessLookupError):
                        os.killpg(proc.pid, signal.SIGKILL)
                    proc.wait(timeout=5)
    finally:
        os.close(master)


def exercise(root, server, mode, standalone):
    with environment(root, server, mode) as (env, work):
        args = ["--no-daemon"] if standalone else []
        with terminal(env, work, *args, "Initial request") as master:
            thread = check_delivery(server, mode, standalone, master, env, work, root)
        if standalone:
            return
        with terminal(env, work, "resume", thread, "Resume control") as master:
            await_screen(master, 6)
            assert outputs(server.requests[5], "function_call_output") == [
                "synthetic exit 7"
            ]
            with unix_connect(str(root / ".codex" / CONTROL)) as conn:
                peer = Client(conn, "test_reconnect")
                deliver(peer, thread, "synthetic exit 8")
                await_screen(master, 7)
                assert outputs(server.requests[6], "function_call_output") == [
                    "synthetic exit 7",
                    "synthetic exit 8",
                ]
            print(
                "Reopened the same thread, recovered the previous result and received another."
            )


def check_delivery(server, mode, standalone, master, env, work, root):
    await_screen(master, 3)
    assert server.method == ("exec" if mode else "exec_command")
    threads = set()
    for index, case in enumerate(("detached", "held"), 1):
        (job,) = (work / case / "jobs").iterdir()
        spec = json.loads((job / "job.json").read_text())
        threads.add(spec["session_id"])
        # A detached sandbox can disappear before the child writes anything.
        output = job / "output.log"
        log = output.read_text().splitlines() if output.exists() else []
        (entry,) = [
            item
            for item in server.requests[index]
            if item.get("call_id") == f"call_{index}"
            and item["type"].endswith("call_output")
        ]
        evidence = str(entry["output"])
        assert "RUN_OK" in evidence and job.name in evidence
        result = job / "result.json"
        code = json.loads(result.read_text())["exit_code"] if result.exists() else None
        if case == "held":
            assert log and log[0] == "started" and code == 42 and "finished" in log
        print(
            f"{case}: started={'started' in log}, socket={log[1] if len(log) > 1 else 'unknown'}, exit={code}, finished={'finished' in log}"
        )
    (thread,) = threads
    sock = root / ".codex" / CONTROL
    if standalone:
        assert not sock.is_socket()
        print("Standalone client has no shared endpoint.")
        return
    # Independently test the host-side API with synthetic data.
    assert sock.is_socket()
    with unix_connect(str(sock)) as conn:
        peer = Client(conn, "test_peer")
        assert thread in peer.call("thread/loaded/list")["data"]
        receipt = deliver(peer, thread, "synthetic exit 7")
        await_screen(master, 4)
        assert outputs(server.requests[3], "function_call_output") == [
            "synthetic exit 7"
        ]
        history = peer.call("thread/read", threadId=thread, includeTurns=True)[
            "thread"
        ]["turns"]
        assert history[-1]["id"] == receipt
        print("Peer delivery reached the original TUI and provider.")
    subprocess.run(
        [
            "codex",
            "queue",
            "--thread",
            thread,
            "--message",
            "Queue control",
            "--resume",
        ],
        cwd=work,
        env=env,
        capture_output=True,
        timeout=10,
        check=True,
    )
    await_screen(master, 5)
    item = server.requests[4][-1]
    assert (
        item["type"] == "message"
        and item["role"] == "user"
        and "Queue control" in str(item["content"])
    )
    print("Queue control reached the TUI as a user message.")
    return thread


if __name__ == "__main__":
    if not __debug__ or not sys.platform.startswith("linux") or not BINARY.is_file():
        raise SystemExit("Requires Linux, enabled assertions and cargo build --locked")
    subprocess.run(["codex", "--version"], check=True)
    for mode, standalone in [(False, False), (True, False), (True, True)]:
        print("code mode", mode, "standalone", standalone, flush=True)
        with (
            tempfile.TemporaryDirectory(dir="/var/tmp") as tmp,
            ThreadingHTTPServer(("127.0.0.1", 0), CliFixture) as server,
        ):
            server.requests = []
            threading.Thread(target=server.serve_forever, daemon=True).start()
            try:
                exercise(Path(tmp), server, mode, standalone)
            finally:
                server.shutdown()
