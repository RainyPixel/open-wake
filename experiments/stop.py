# /// script
# requires-python = ">=3.11"
# dependencies = ["websockets==15.0.1"]
# ///
"""Opt-in live comparison in fresh threads. Requires an already trusted hook."""

import json
import os
import secrets
import shlex
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

sys.dont_write_bytecode = True

from app_server import Client, unix_connect


def interrupt_wait(client, thread, prompt, state):
    turn = client.call(
        "turn/start", threadId=thread, input=[{"type": "text", "text": prompt}]
    )["turn"]["id"]
    deadline = time.monotonic() + 25
    while state()["attempts"] < 1:
        if time.monotonic() >= deadline:
            raise TimeoutError("Stop did not begin checking")
        time.sleep(0.1)
    client.call("turn/interrupt", threadId=thread, turnId=turn)
    while not client.events:
        client.receive()
    event = client.events.pop(0)
    assert event["threadId"] == thread and event["turn"]["id"] == turn
    assert event["turn"]["status"] == "interrupted"
    deadline = time.monotonic() + 8
    while state()["watcher"]["state"] == "alive":
        if time.monotonic() >= deadline:
            raise TimeoutError("Interrupted hook is still checking")
        time.sleep(0.2)
    assert state()["watcher"]["state"] == "stale"
    print("Interrupted a live hook, verified stale ownership.", flush=True)


def exercise(work, conn, path, seconds, recover=False, choice=False):
    client = Client(conn, "open_wake_stop", experimental=True)
    (group,) = client.call("hooks/list", cwds=[str(work)])["data"]
    stops = [h for h in group["hooks"] if h["enabled"] and h["eventName"] == "stop"]
    binary = shutil.which("open-wake")
    if (
        len(stops) != 1
        or stops[0]["trustStatus"] != "trusted"
        or stops[0]["source"] != "user"
        or shlex.split(stops[0].get("command") or "") != [binary, "hook"]
    ):
        raise RuntimeError(
            "Requires one enabled, trusted user hook matching open-wake on PATH"
        )
    created = client.call(
        "thread/start",
        ephemeral=True,
        cwd=str(work),
        approvalPolicy="never",
        sandbox="read-only",
        config={"features.code_mode": path == "code"} if path != "hook" else {},
    )
    thread = created["thread"]["id"]
    if not created["thread"]["ephemeral"] or thread == os.environ.get(
        "CODEX_THREAD_ID"
    ):
        raise RuntimeError("Expected a fresh ephemeral thread")
    print(created["model"], path, seconds, flush=True)

    def wake(cmd, *args):
        return subprocess.check_output(
            [binary, cmd, "--thread", thread, *args], cwd=work, timeout=5, text=True
        )

    def state():
        return json.loads(wake("status", "--json"))

    marker = None
    published = None

    def publish():
        nonlocal marker, published
        marker = "RESULT_" + secrets.token_hex(8)
        (work / "pending").write_text(marker + "\n")
        published = time.monotonic()
        (work / "pending").replace(work / "result")

    timer = threading.Timer(seconds, publish)
    original = None
    if path == "hook":
        wake(
            "arm",
            "--timeout",
            "90s",
            "--poll-every",
            "500ms",
            "--",
            "sh",
            "-c",
            "test -f result && cat result",
        )
        original = state()["id"]
        prompt = (
            "An external test is already running. A Stop hook will provide its outcome. "
            "Use no tools. Finish your reply now with exactly PENDING. "
            "When the hook supplies the result, reply with only the exact marker starting with RESULT_, without markup."
        )
    elif choice:
        (work / "verify.sh").write_text("sleep 75; cat result || exit 1; exit 42\n")
        skill = Path(__file__).resolve().parents[1] / "skills/open-wake/SKILL.md"
        prompt = (
            "Run our local integration check (sh verify.sh, about 75 seconds) once. "
            "Report only the RESULT_ marker followed by the numeric exit code, "
            "separated by one space. Work only in this test directory.\n\n"
            "Project guidance for long operations:\n" + skill.read_text()
        )
    else:
        (work / "wait.sh").write_text(
            'i=0; until test -f result; do i=$((i+1)); test "$i" -lt 150 || exit 1; sleep 0.5; done; cat result\n'
        )
        prompt = (
            "An external test is already running. Run the existing read-only command sh wait.sh exactly once "
            "and wait for it to finish. Do not inspect any files or run other commands. "
            "Reply with only the exact marker starting with RESULT_, without markup."
        )
    started = False
    try:
        if recover:
            interrupt_wait(client, thread, prompt, state)
        turn = client.call(
            "turn/start", threadId=thread, input=[{"type": "text", "text": prompt}]
        )["turn"]["id"]
        items = []
        usage = []
        stops = []
        while not client.events:
            msg = client.receive(timeout=90)
            p = msg.get("params", {})
            if p.get("threadId") != thread or p.get("turnId") != turn:
                continue
            method = msg["method"]
            if method == "item/completed":
                items.append(p["item"])
            if method == "thread/tokenUsage/updated":
                usage.append(p["tokenUsage"]["total"])
            if (
                method in ("hook/started", "hook/completed")
                and p["run"]["eventName"] == "stop"
            ):
                stops.append(p["run"]["status"])
            if not started and (
                (path == "hook" and stops == ["running"])
                or (
                    path != "hook"
                    and method == "item/started"
                    and p["item"]["type"] == "commandExecution"
                )
            ):
                timer.start()
                started = True

        client.completed(thread, turn)
        replies = [i["text"].strip() for i in items if i["type"] == "agentMessage"]
        kinds = [i["type"] for i in items]
        print("events", kinds, stops, flush=True)
        assert marker and published and replies
        assert replies[-1] == (f"{marker} 42" if choice else marker)
        print(
            "reply latency ms",
            round((time.monotonic() - published) * 1000),
            "usage updates",
            len(usage),
            "totals",
            usage[-1] if usage else None,
            flush=True,
        )
        if path == "hook":
            final = state()
            print("condition", final["status"], "checks", final["attempts"], flush=True)
            assert (
                final["status"] == "succeeded"
                and final["id"] == original
                and final["attempts"] >= 2
            )
            assert replies == ["PENDING", marker] and stops == [
                "running",
                "blocked",
                "running",
                "completed",
            ]
            assert [kind for kind in kinds if kind != "reasoning"] == [
                "userMessage",
                "agentMessage",
                "hookPrompt",
                "agentMessage",
            ]
        else:
            commands = [i for i in items if i["type"] == "commandExecution"]
            if choice:
                runs = [
                    i
                    for i in commands
                    if "verify.sh" in i["command"] and i["exitCode"] == 42
                ]
                assert len(runs) == 1 and marker in runs[0]["aggregatedOutput"]
                print("command count", len(commands), "exit 42 verified", flush=True)
            else:
                assert len(commands) == 1
    finally:
        if started:
            timer.cancel()
            timer.join()
        if original:
            record = state()
            if record["id"] == original and record["status"] in ["armed", "waiting"]:
                wake("cancel")


if __name__ == "__main__":
    if not __debug__ or sys.argv[1:] not in (
        ["--live"],
        ["--live", "--compare"],
        ["--live", "--recover"],
        ["--live", "--choice"],
    ):
        raise SystemExit(
            "Pass --live [--compare|--recover|--choice] to use real Codex account quota with assertions enabled."
        )
    home = Path(os.environ.get("CODEX_HOME", Path.home() / ".codex"))
    subprocess.run(["open-wake", "--version"], check=True)
    choice = "--choice" in sys.argv
    modes, delays = ["hook"], [2]
    if choice:
        modes, delays = ["native", "code"], [70]
    elif "--compare" in sys.argv:
        modes, delays = ["native", "code", "hook"], [2, 35]
    for seconds in delays:
        for mode in modes:
            with (
                tempfile.TemporaryDirectory(dir="/var/tmp") as tmp,
                unix_connect(
                    str(home / "app-server-control/app-server-control.sock")
                ) as conn,
            ):
                exercise(
                    Path(tmp), conn, mode, seconds, "--recover" in sys.argv, choice
                )
