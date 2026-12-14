# /// script
# requires-python = ">=3.11"
# dependencies = ["websockets==15.0.1"]
# ///
"""Linux-only comparison of launcher exit and Codex session yield."""

import json
import os
import re
import select
import shlex
import subprocess
import sys
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from http.server import ThreadingHTTPServer
from pathlib import Path

sys.dont_write_bytecode = True

from app_server import Client, app_server, unix_connect
from cli_session import BINARY, CliFixture


def gate(path):
    return f'i=0; until test -f {path}; do i=$((i+1)); test "$i" -lt 400 || exit 99; sleep .05; done'


def command(case):
    child = f"echo $$ > child; {gate('finish')}; echo 42 > tmp; mv tmp done; exit 42"
    if case in ("native", "cleanup"):
        return child
    if case == "arm":
        arm = shlex.join(
            [
                str(BINARY),
                "arm",
                "--state-dir",
                "state",
                "--timeout",
                "15s",
                "--poll-every",
                "100ms",
                "--",
                "sh",
                "-c",
                "test -f done && cat done",
            ]
        )
        return f"set -e; {arm}; {child}"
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
            child,
        ]
    )
    barrier = "leave" if case == "detached" else "jobs/*/result.json"
    return f"set -e; {run}; echo $$ > launcher; {gate(barrier)}; echo RUN_OK"


class Probe(CliFixture):
    def action(self, index):
        return self.server.action if index % 2 else None


def descendants(pid):
    for children in Path(f"/proc/{pid}/task").glob("*/children"):
        try:
            pids = children.read_text().split()
        except FileNotFoundError:
            continue
        for child in pids:
            yield int(child)
            yield from descendants(child)


def watch(root_pid, work, case, stack):
    # Only track processes spawned by this disposable App Server.
    jobs = list(work.glob("jobs/*/job.json"))
    roles = {int((work / "child").read_text()): "child"}
    if case in ("held", "detached"):
        (job,) = jobs

        # The first heartbeat can precede publication of both process IDs.
        def published():
            spec = json.loads(job.read_text())
            return spec if spec["child_pid"] and spec["supervisor_pid"] else None

        spec = wait_until(published)
        assert spec["child_pid"] in roles
        roles[spec["supervisor_pid"]] = "supervisor"
        roles[int((work / "launcher").read_text())] = "launcher"
    found = {}
    roles[1] = "init"
    namespace = None
    for pid in descendants(root_pid):
        proc = Path(f"/proc/{pid}")
        try:
            info = (proc / "status").read_text()
            ids = [
                int(x)
                for x in re.search(r"^NSpid:\s*(.+)", info, re.MULTILINE)[1].split()
            ]
            cwd = (proc / "cwd").resolve(strict=True)
            if cwd != work or len(ids) < 2 or ids[-1] not in roles:
                continue
            ns = (proc / "ns/pid").readlink()
            assert namespace is None or namespace == ns
            namespace = ns
            fd = os.pidfd_open(pid)
            stack.callback(os.close, fd)
            found[roles[ids[-1]]] = fd
        except (FileNotFoundError, ProcessLookupError, PermissionError):
            continue
    assert set(found) == set(roles.values()), found
    return found


def tool_result(server):
    (entry,) = [
        i
        for i in server.requests[-1]
        if i.get("call_id") == f"call_{len(server.requests) - 1}"
        and i["type"].endswith("call_output")
    ]
    payload = entry["output"]
    if isinstance(payload, str):
        session = re.search(r"Process running with session ID (\d+)", payload)
        code = re.search(r"Process exited with code (\d+)", payload)
        return {
            "session_id": int(session[1]) if session else None,
            "exit_code": int(code[1]) if code else None,
            "output": payload,
        }
    return json.loads(payload[-1]["text"])


def hook(work, thread, turn):
    # Simulate just the host event. No hook is installed in the fixture.
    event = {"hook_event_name": "Stop", "session_id": thread, "turn_id": turn}
    raw = subprocess.check_output(
        [BINARY, "hook", "--state-dir", work / "state"],
        cwd=work,
        input=json.dumps(event),
        text=True,
        timeout=5,
    )
    return json.loads(raw)


def wait_until(predicate):
    deadline = time.monotonic() + 6
    while not (value := predicate()):
        if time.monotonic() >= deadline:
            raise TimeoutError("Fixture did not reach the expected state")
        time.sleep(0.025)
    return value


def wait_for_exit(fds):
    for role, fd in fds.items():
        assert select.select([fd], [], [], 3)[0], f"{role} still running"


def state_visibility(sock, root, server, mode):
    # Simulate the same runtime directory with different write permissions.
    work = root / "visibility"
    work.mkdir()
    runtime = root / "runtime"
    runtime.mkdir()
    with (
        tempfile.TemporaryDirectory(prefix="open-wake-", dir="/tmp") as fallback,
        unix_connect(sock) as conn,
    ):
        owner = Client(conn, "visibility")
        thread = owner.call(
            "thread/start",
            ephemeral=True,
            approvalPolicy="never",
            sandbox="workspace-write",
            cwd=str(work),
        )["thread"]["id"]
        env = {
            "PATH": os.environ["PATH"],
            "HOME": str(root),
            "USER": Path(fallback).name.removeprefix("open-wake-"),
            "XDG_RUNTIME_DIR": str(runtime),
        }
        server.requests = []

        def register(*, writable):
            cmd = shlex.join(
                [
                    "env",
                    *(f"{key}={value}" for key, value in env.items()),
                    str(BINARY),
                    "arm",
                    "--timeout",
                    "15s",
                    "--",
                    "true",
                ]
            )
            server.action = "exec_command", {"cmd": cmd}
            turn = owner.call(
                "turn/start",
                threadId=thread,
                input=[{"type": "text", "text": "Register"}],
            )["turn"]["id"]
            owner.completed(thread, turn)
            assert server.method == ("exec" if mode else "exec_command")
            result = tool_result(server)
            if writable:
                assert result["exit_code"] == 0
            else:
                assert (
                    result["exit_code"] != 0
                    and "Use native waiting" in result["output"]
                )
            return subprocess.check_output(
                [BINARY, "status", "--thread", thread, "--json"],
                env=env,
                cwd=work,
                text=True,
                timeout=5,
            )

        assert json.loads(register(writable=False)) is None
        assert not list(Path(fallback).iterdir())
        env["OPEN_WAKE_STATE_DIR"] = str(work / "shared")
        visible = json.loads(register(writable=True))
        assert visible["status"] == "armed" and visible["session_id"] == thread
        print(
            "state: inaccessible runtime rejected, explicit shared registration visible"
        )


def run(sock, root_pid, work, case, server, mode):
    work.mkdir()
    with unix_connect(sock) as conn, ExitStack() as stack:
        owner = Client(conn, "lifetime", experimental=case == "cleanup")
        thread = owner.call(
            "thread/start",
            ephemeral=True,
            approvalPolicy="never",
            sandbox="workspace-write",
            cwd=str(work),
        )["thread"]["id"]
        server.requests = []

        def start(tool, **args):
            server.action = tool, args
            return owner.call(
                "turn/start",
                threadId=thread,
                input=[{"type": "text", "text": "Measure"}],
            )["turn"]["id"]

        turn = start(
            "exec_command",
            cmd=command(case),
            yield_time_ms=8000 if case == "detached" else 250,
        )
        wait_until(
            lambda: (work / "child").exists() and (work / "child").stat().st_size
        )
        if case in ("detached", "held"):
            wait_until(
                lambda: (
                    (work / "launcher").exists() and (work / "launcher").stat().st_size
                )
            )
        fds = watch(root_pid, work, case, stack)
        if case == "detached":
            (work / "leave").touch()
        owner.completed(thread, turn)
        assert server.method == ("exec" if mode else "exec_command")
        evidence = tool_result(server)
        if case == "detached":
            assert "RUN_OK" in evidence["output"] and evidence["exit_code"] == 0
            wait_for_exit(fds)
            assert not (work / "done").exists() and not list(
                work.glob("jobs/*/result.json")
            )
            print(
                "detached: launcher, PID 1, supervisor and child exited before release"
            )
            return

        assert evidence["session_id"] and evidence.get("exit_code") is None
        assert not select.select(list(fds.values()), [], [], 0)[0]
        if case == "cleanup":
            owner.call("thread/backgroundTerminals/clean", threadId=thread)
            wait_for_exit(fds)
            assert not (work / "done").exists()
            print("cleanup: explicit terminal cleanup stopped the pending command")
            return

        if case in ("held", "arm"):
            # Start the handler before the job is allowed to publish its result.
            state = work / "state" / f"{thread}.json"
            with ThreadPoolExecutor(max_workers=1) as pool:
                pending = pool.submit(hook, work, thread, turn)
                wait_until(lambda: json.loads(state.read_text())["attempts"] > 0)
                assert not pending.done()
                (work / "finish").touch()
                result = pending.result()
            assert result["decision"] == "block"
            expected = "exit code 42" if case == "held" else "\n42\n"
            assert expected in result["reason"], result
            assert hook(work, thread, turn) == {}
        else:
            (work / "finish").touch()
        wait_for_exit(fds)
        assert (work / "done").read_text().strip() == "42"
        if case == "held":
            (result_file,) = work.glob("jobs/*/result.json")
            assert json.loads(result_file.read_text())["exit_code"] == 42
        assert len(server.requests) == 2
        owner.completed(
            thread,
            start(
                "write_stdin",
                session_id=evidence["session_id"],
                chars="",
                yield_time_ms=1000,
            ),
        )
        result = tool_result(server)
        assert result["exit_code"] == (0 if case == "held" else 42), result
        print(
            f"{case}: survived turn, job exit 42, collected session exit {result['exit_code']}"
        )


if __name__ == "__main__":
    if not __debug__ or not sys.platform.startswith("linux") or not BINARY.is_file():
        raise SystemExit("Requires Linux, enabled assertions and cargo build --locked")
    subprocess.run(["codex", "--version"], check=True)
    for mode in [False, True]:
        print("Code Mode", mode)
        with (
            tempfile.TemporaryDirectory(dir="/var/tmp") as tmp,
            ThreadingHTTPServer(("127.0.0.1", 0), Probe) as server,
        ):
            threading.Thread(target=server.serve_forever, daemon=True).start()
            try:
                root = Path(tmp)
                with app_server(root, server.server_port, mode) as (sock, pid):
                    state_visibility(sock, root, server, mode)
                    for case in ["detached", "native", "arm", "held", "cleanup"]:
                        run(sock, pid, root / case, case, server, mode)
            finally:
                server.shutdown()
