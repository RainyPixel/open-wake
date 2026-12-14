# /// script
# requires-python = ">=3.11"
# dependencies = ["websockets==15.0.1"]
# ///
"""Exercise automatic Stop with the checkout binary and a local provider."""

import json
import secrets
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

sys.dont_write_bytecode = True

from app_server import Client, app_server, job_result, local_provider, unix_connect
from stop import interrupt_wait


def exercise(root, server, mode):
    binary = root / "open-wake"
    shutil.copy2(Path("target/debug/open-wake"), binary)
    home = root / ".codex"
    work = root / "work"
    work.mkdir()
    env = {}

    def prepare(config):
        config["OPEN_WAKE_STATE_DIR"] = str(root / "state")
        env.update(config)
        subprocess.run(
            [binary, "setup", "--scope", "user"],
            cwd=work,
            env=env,
            check=True,
            stdout=subprocess.DEVNULL,
        )

    with (
        app_server(root, server.server_port, mode, prepare=prepare) as (sock, _),
        unix_connect(sock) as conn,
    ):
        client = Client(conn, "candidate", experimental=True)

        def listed():
            (group,) = client.call("hooks/list", cwds=[str(work)])["data"]
            (hook,) = group["hooks"]
            return hook

        hook = listed()
        command = f"'{binary}' hook"
        path = home / "hooks.json"
        expected = {
            "type": "command",
            "command": command,
            "statusMessage": "open-wake: waiting for armed condition",
            "timeout": 604800,
        }
        # Only the fixed, synchronous checkout handler in this disposable home.
        if (
            json.loads(path.read_text())["hooks"] != {"Stop": [{"hooks": [expected]}]}
            or hook["key"] != f"{path}:stop:0:0"
            or hook["command"] != command
            or hook["source"] != "user"
            or hook["eventName"] != "stop"
            or not hook["enabled"]
            or hook["trustStatus"] != "untrusted"
        ):
            raise RuntimeError("Unexpected test hook")
        client.call(
            "config/batchWrite",
            edits=[
                {
                    "keyPath": "hooks.state",
                    "value": {hook["key"]: {"trusted_hash": hook["currentHash"]}},
                    "mergeStrategy": "upsert",
                }
            ],
        )
        assert listed()["trustStatus"] == "trusted"

        def fresh_thread():
            return client.call(
                "thread/start",
                ephemeral=True,
                cwd=str(work),
                approvalPolicy="never",
                sandbox="read-only",
            )["thread"]["id"]

        thread = fresh_thread()
        job = job_result(root, thread).split()[0]
        turn = client.call(
            "turn/start",
            threadId=thread,
            input=[{"type": "text", "text": "Report job outcome"}],
        )["turn"]["id"]
        client.completed(thread, turn)
        assert len(server.requests) == 2
        report = json.dumps(server.requests[-1])
        assert job in report and "exit code 42" in report
        print("code mode", mode, "job exit 42 reached provider", flush=True)

        for case in ["ready", "cancel", "interrupt"]:
            thread = fresh_thread()

            def wake(cmd, *args, thread=thread):
                return subprocess.check_output(
                    [binary, cmd, "--thread", thread, *args],
                    cwd=work,
                    env=env,
                    timeout=5,
                )

            def state():
                return json.loads(wake("status", "--json"))

            wake(
                "arm",
                "--timeout",
                "45s",
                "--poll-every",
                "30s" if case == "cancel" else "200ms",
                "--",
                "sh",
                "-c",
                "test -f result && cat result",
            )
            original = state()["id"]
            prompt = "Check external work"
            before = len(server.requests)
            if case == "interrupt":
                interrupt_wait(client, thread, prompt, state)
                assert len(server.requests) == before + 1
                before += 1
            baseline = state()["attempts"]
            turn = client.call(
                "turn/start", threadId=thread, input=[{"type": "text", "text": prompt}]
            )["turn"]["id"]
            deadline = time.monotonic() + 10
            while state()["attempts"] - baseline < (1 if case == "cancel" else 2):
                if time.monotonic() > deadline:
                    raise TimeoutError("Stop did not start checking")
                time.sleep(0.05)
            assert len(server.requests) == before + 1
            assert ("exec" in server.tools) == ("wait" in server.tools) == mode
            marker = "RESULT_" + secrets.token_hex(8)
            if case == "cancel":
                wake("cancel")
            else:
                (work / "tmp").write_text(marker)
                (work / "tmp").replace(work / "result")
            client.completed(thread, turn)
            final = state()
            assert final["id"] == original
            if case == "cancel":
                assert (
                    final["status"] == "cancelled"
                    and len(server.requests) == before + 1
                )
            else:
                assert (
                    final["status"] == "succeeded"
                    and len(server.requests) == before + 2
                )
                assert json.dumps(server.requests[-1]).count(marker) == 1
                (work / "result").unlink()
            print(
                "code mode",
                mode,
                case,
                final["status"],
                "provider requests",
                len(server.requests) - before,
                flush=True,
            )


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Run with assertions enabled")
    for mode in [False, True]:
        with (
            tempfile.TemporaryDirectory(dir="/var/tmp") as tmp,
            local_provider() as server,
        ):
            server.release.set()
            exercise(Path(tmp), server, mode)
