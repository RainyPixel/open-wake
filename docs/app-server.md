# Codex App Server delivery experiment

**Keep the [Stop hook](protocol.md) for now.** Option B sends a result to
the original thread through a second App Server client. This works from a
host with access to the shared server. In the workspace-write test, the
detached job reported no final result and could not access the socket. An
acknowledged result queued during a turn can also disappear on interruption.
These findings prevent a general replacement on the tested release.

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

## Interactive CLI

The [Linux CLI probe](../experiments/cli_session.py) starts ordinary Codex
in a disposable terminal with a local provider, a fresh home and
`workspace-write`. It supplies the initial prompt on the command line.
There is no custom server address, hook or simulated user typing. The
provider issues a real `exec_command` directly or through JavaScript in
Code Mode. Both calls run the checkout's binary without a thread override.

| Check on Codex CLI 0.177.4 | Result with Code Mode off and on |
| --- | --- |
| Identify the session | Both job records contained the same session ID. The shared server listed that thread as loaded. |
| Access from inside the job | Following the default control socket path with `stat -L` returned permission denied. The host could connect. |
| Let the launching tool return immediately | The tool received a successful launch report, including the job ID. The child logged its start. By the end of the control run there was no completion marker or `result.json`. |
| Keep the launching tool alive for two seconds | The identical one-second job logged completion and recorded exit 42. |
| Submit synthetic output from an independent host client | The provider received a tool result. The original CLI displayed the new reply. |
| Close the CLI and run `codex resume` | The provider saw the previous tool result. A second delivery reached the reopened CLI. |
| [`codex queue --resume`](https://learn.chatgpt.com/docs/developer-commands) | The short test message appeared as user input. This changes the source of the information. |

A separate Code Mode run with `--no-daemon` had no shared endpoint in the
fresh home. The same difference between the two job lifetimes appeared.
Remote servers were not tested.

These are two independent checks. The host supplied synthetic output to
test CLI routing. A job in this sandbox could not demonstrate that path
itself. The missing result alone left the child’s fate unclear. The follow-up
[process test](#process-lifetime) checks the processes directly.

In a separate host-side control, a supervised child survived the tool return,
saw its own thread in the shared server's loaded list and recorded exit 42.
That check only read server state. Capabilities depend on the execution
environment, even on the same host.

## Process lifetime

The [lifetime probe](../experiments/lifetime.py) compares shell exit with a
native `exec_command` yield on Linux, using Codex CLI 0.177.4, a local
provider and a fresh `workspace-write` thread per case. The results matched
with direct tool calls and JavaScript Code Mode.

The child waits for a release file. While it waits, the fixture maps
namespace-local PIDs to descendants of its own App Server using the private
working directory and the PID namespace. It opens Linux pidfds before
releasing the launcher. These handles report process exit even if a PID is
subsequently reused. No signal is sent through them.

| Case | Observation |
| --- | --- |
| Detached `run` | After the launch report the shell exited with 0. PID 1, the shell, supervisor and child all exited before the child was released. No job result was recorded. |
| Native command | The tool yielded a session ID. PID 1 and the command were alive at `turn/completed`. A later turn collected exit 42 through `write_stdin`. |
| Native command with `arm` | A predicate waited for an atomically published outcome file. It woke once with the value 42. The command session separately returned 42. |
| `run` with a live parent shell | As a control, the shell waited until the supervisor wrote the result. The tool yielded. All four processes survived the turn. The shell returned 0 and the job recorded 42. |
| Explicit terminal cleanup | After the tool yielded and the turn ended, the experimental `thread/backgroundTerminals/clean` call stopped the pending native command in that test thread. |

The distinction is the lifetime of the direct command. This Codex release
[creates a PID namespace](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/linux-sandbox/src/bwrap.rs#L373-L386)
and runs the [inner supervisor as PID 1](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/linux-sandbox/src/launcher.rs#L41-L53)
in the tested configuration. It [exits with the direct command](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/linux-sandbox/src/linux_run_main.rs#L346-L362).
[Linux terminates the remaining processes](https://man7.org/linux/man-pages/man7/pid_namespaces.7.html)
when that namespace's init exits. Creating a new Unix session with `setsid`
leaves the Open Wake supervisor in the same PID namespace.

A native session can span turns while its command is running. It still
depends on Codex and can be [evicted](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/core/src/unified_exec/process_manager.rs#L1841-L1912).
The probe explicitly starts the collection turn. In the two notification
cases it invokes the real hook handler with synthetic Stop input and a
shared test state directory. It verifies one response and a subsequent
no-op. It does not establish automatic hook invocation or survival across
a host restart. The held shell is an experimental control. No foreground
mode is currently shipped.

## Wait visibility

The same probe gives the tool and a host-side `status` process identical
values for `USER` and `XDG_RUNTIME_DIR`. The runtime directory is writable
only on the host. With both Code Mode settings, `arm` succeeded in the
sandbox and wrote to the private test fallback under `/tmp`. The host
selected the runtime directory and reported no condition for that thread.
Setting `OPEN_WAKE_STATE_DIR` to the same writable test directory on both
sides made a second registration visible. This check reads metadata only.

In a separate fresh profile, after `setup --scope user`, Codex reported
`enabled: true` and `trustStatus: untrusted` through `hooks/list`. No trust
decision was made. An automatic Stop test still needs a reviewed hook and
a compatible execution environment. A hook can run predicates with its own
permissions. Do not have a more privileged hook execute commands supplied
through sandbox-writable state.

## Interruptions and missing responses

The [delivery probe](../experiments/delivery.py) uses a unique result marker
in a disposable thread with Code Mode on and off.

- When a second client observed `turn/started` and the sender discarded its
  response, a fresh connection recovered one matching history item. The
  provider received the marker once. No replay was needed.
- When the sender disconnected immediately after writing, we saw both outcomes
  within the one-second window across runs. Some requests appeared in history
  and reached the provider. Others appeared in neither place. A negative
  snapshot cannot establish that submission failed.
- When a result arrived during a held request, the server acknowledged it
  with the active turn ID. Interrupting that turn before releasing the
  request left the marker absent from history and the next user request.

An RPC response, a persisted item and a subsequent model request are
different observations. Retain the job result on uncertainty. A matching
history item is evidence against replay. An absent item does not authorize
a retry, resuming an interrupted conversation or restarting the job.

## Live model

The [opt-in smoke test](../experiments/live.py) creates a disposable
read-only thread on a running local daemon. After an initial acknowledgement,
a separate client submits a real job ID and exit code. With `gpt-6.3-astra`
the next turn returned the exact ID and code 42. The first prompt described
the expected response. This verifies model receipt in an idle thread.
The harness launched the job, so autonomous tool selection, latency and
cost savings remain unmeasured.

## Reproduce

Run from the checkout with Rust, Codex CLI, Python 3.11+ and `uv`. The
scripts use the default Cargo target directory and pin their Python dependency.
The first run may download it. These tests use isolated state and a loopback
provider. The CLI and lifetime tests require Linux with pidfd support. The lifetime
test also expects a separate PID namespace and readable procfs for its own
children. The CLI test needs space for a temporary copy of the Codex daemon.

```console
cargo build --locked
uv run experiments/app_server.py
uv run experiments/delivery.py
uv run experiments/cli_session.py
uv run experiments/lifetime.py
```

The following separate check **uses real account quota**. It requires a
running local shared server, explicitly creates an ephemeral thread and
never takes a destination thread ID from the caller.

```console
uv run experiments/live.py --live
```

## Criteria for reconsidering option B

- Demonstrate a supported job lifetime and a reachable, unambiguous original
  endpoint in each intended environment. Preserve the user's permission
  boundaries. Avoid a custom launcher and a permanent Open Wake daemon.
- Show a complete job-to-model path and an external `arm` observation. Verify
  cancellation, interruptions, a change of task, unavailable servers and
  uncertain submissions without blind replay or redirecting user intent.
- Compare native waiting, the hook and tool output with real workloads.
  Measure request counts, tokens, latency and correct results. Keep model
  control over tool selection and subsequent actions.

The [shared work](../ROADMAP.md#committed-work) can proceed independently.
