# Codex App Server delivery experiment

**Decision pending.** Keep the synchronous [Stop hook](protocol.md) as the
only supported delivery path. Evaluate a second App Server client that sends a
job result to the original thread (option B). The model chooses when to wait
and how to act on a result. Open Wake does not intercept commands, run the
interactive client or decide which task the user should work on.

## What the first test establishes

On Linux with Codex CLI 0.177.4 and Open Wake 0.4.2, two independent clients
connected to one isolated App Server over a Unix socket. The first client
created a persistent thread. The second needed only that socket and thread ID
to submit output to the loaded thread. It did not subscribe to the thread
before sending the first result.

The [probe](../experiments/app_server.py) uses a real supervisor for one
command that exits with code 42. The probe reads its result and submits it
through the [App Server API](https://learn.chatgpt.com/docs/app-server).
The remaining messages are synthetic. No hook is installed. The probe itself
bridges the job and the server. Shipping Open Wake still uses the hook.

```json
{
  "id": 2,
  "method": "turn/start",
  "params": {
    "threadId": "<original thread ID>",
    "input": [],
    "toolOutput": { "name": "open_wake", "output": "<job ID> exit 42" }
  }
}
```

| Case | Observed on both Code Mode settings |
| --- | --- |
| Idle after the initial turn | The owner saw a new turn complete. The model request contained the job ID and exit code as `function_call_output`. |
| Delivery during a held model request | The server returned the active turn ID. A further request in that turn included the new output. |
| Same payload sent again after completion | A new turn ran. Two copies of the report appeared in history. Matching text alone does not prevent duplicate delivery. |
| New server process using the same Codex home | Direct delivery returned `-32600` with `thread not found`. |
| Explicit `thread/resume` after restart | The original thread and its `functionCallOutput` items were available. A new delivery reached the provider. |

The probe checks the tools offered to the provider with Code Mode on and off.
A local fixture returns fixed Responses API events. It observes requests and
holds one open to exercise concurrent delivery. It does not execute JavaScript,
measure token cost or show how a model would respond to a late result.

## Reproduce

Use a Unix checkout with Rust, Codex CLI, Python 3.11+ and `uv`. Run from the
repository root with the default Cargo target directory.

```console
cargo build --locked
uv run experiments/app_server.py
```

The script pins its Python dependency. The first run may download it.
Each configuration uses a temporary home, private socket, isolated job and
condition directories and a loopback model provider. It does not use a
personal thread or require an API key. The test intentionally submits the
same result twice. Run it only against its disposable server.

## What would justify switching

1. **Reach the original CLI thread.** Start with a normal interactive Codex
   session. Verify how an explicitly launched job can identify the correct
   server and thread without a wrapper. Check the shared daemon, client exit
   and reconnect, and define the boundary for standalone and remote sessions.
   Do not guess a server or silently resume an unrelated thread.
2. **Respect interruption.** Check user cancellation, an interrupted turn,
   fresh user input and a change of task while a job runs. A late result must
   remain evidence. It must not instruct the agent to resume abandoned work.
   Test `arm` with a temporary observer as well as supervised commands.
3. **Resolve uncertain delivery.** Distinguish an unavailable server, rejection,
   acceptance and observed continuation. Drop the reply after submission and
   check what can be recovered. Avoid blind replay or automatic fallback to
   another transport. Preserve the job result for inspection and never restart
   the command during recovery.
4. **Compare costs and outcomes.** Compare against the current hook and
   [`codex queue --resume`](https://learn.chatgpt.com/docs/developer-commands)
   in disposable sessions. Queue sends text and can exit successfully after
   a resume warning. Verify actual continuation. Run real-model scenarios
   with and without Code Mode, including native waiting, and record request
   counts, tokens, latency and correct outcomes.

Choose one production path after these checks. If delivery requires controlling
the user's client or makes recovery less reliable, retain the hook. Until then,
prioritize the [shared work](../ROADMAP.md#committed-work) over a new adapter
framework or transport-specific rewrites.
