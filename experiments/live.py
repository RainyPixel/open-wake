# /// script
# requires-python = ">=3.11"
# dependencies = ["websockets==15.0.1"]
# ///
"""Opt-in model smoke test. Uses the local shared Codex daemon and account."""

import os
import sys
import tempfile
from pathlib import Path

sys.dont_write_bytecode = True

from app_server import Client, deliver, job_result, unix_connect


class Observer(Client):
    def __init__(self, socket, name):
        self.replies = {}
        super().__init__(socket, name)

    def receive(self):
        message = super().receive()
        if message.get("method") == "item/completed":
            params = message["params"]
            item = params["item"]
            if item["type"] == "agentMessage":
                self.replies[params["threadId"], params["turnId"]] = item[
                    "text"
                ].strip()
        return message

    def expect(self, thread, turn, text):
        self.completed(thread, turn)
        if self.replies.pop((thread, turn), None) != text:
            raise RuntimeError("Unexpected model reply")


def exercise():
    home = Path(os.environ.get("CODEX_HOME", Path.home() / ".codex"))
    sock = str(home / "app-server-control/app-server-control.sock")
    with (
        tempfile.TemporaryDirectory(dir="/var/tmp") as tmp,
        unix_connect(sock) as first,
        unix_connect(sock) as second,
    ):
        owner = Observer(first, "open_wake_trial")
        peer = Client(second, "open_wake_peer")
        created = owner.call(
            "thread/start",
            ephemeral=True,
            cwd=tmp,
            approvalPolicy="never",
            sandbox="read-only",
        )
        thread = created["thread"]["id"]
        if not created["thread"]["ephemeral"] or thread == os.environ.get(
            "CODEX_THREAD_ID"
        ):
            raise RuntimeError("Expected a fresh ephemeral thread")
        print("Ephemeral thread, model", created["model"])
        prompt = (
            "This is an isolated tool delivery integration test. Do not use any tools. "
            "Reply with exactly READY now. If a standalone open_wake tool result "
            "arrives later, reply with only its exact job ID and exit code separated "
            "by a single space, with no markup."
        )
        initial = owner.call(
            "turn/start", threadId=thread, input=[{"type": "text", "text": prompt}]
        )["turn"]["id"]
        owner.expect(thread, initial, "READY")
        report = job_result(Path(tmp), thread)
        turn = deliver(peer, thread, report)
        assert turn != initial
        owner.expect(thread, turn, report.replace(" exit ", " "))
        print("The new turn returned the exact job ID and exit code 42.")


if __name__ == "__main__":
    if not __debug__ or sys.argv[1:] != ["--live"]:
        raise SystemExit(
            "Pass --live to use real Codex account quota with assertions enabled."
        )
    exercise()
