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
| Let the launching tool return immediately | The tool received a successful launch report, including the job ID. The child sometimes logged its start and sometimes produced no output. No completion marker or `result.json` appeared. |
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

The probe gives the tool and a host-side `status` process identical
values for `USER` and `XDG_RUNTIME_DIR`. The runtime directory is writable
only on the host. On Open Wake 0.4.2, `arm` silently fell back to `/tmp`.
A live `workspace-write` thread confirmed the failure with the installed
trusted hook. The tool recorded an armed condition, Stop ran and the host
saw no registration. The fixture cancelled only its own test wait.

In this checkout the same registration fails immediately with a native
waiting hint. The [Linux probe](../experiments/lifetime.py) verifies both
Code Mode settings, an untouched fallback directory, a JSON null result
from host status and a successful second registration with a shared test
directory. This last check reads metadata only. Never let a more privileged
hook execute predicates from sandbox-writable state.

## Automatic Stop with the candidate

The [candidate probe](../experiments/candidate.py) runs the checkout binary
and a real Codex CLI 0.177.4 App Server against a loopback provider. It creates
a private home and Codex profile for each Code Mode setting. After setup,
`hooks/list` must report one enabled, untrusted user hook. The fixture checks
the entire Stop definition, including the fixed executable path, then records
only that definition's hash in the temporary profile using the
[Codex integration test pattern](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/app-server/tests/suite/v2/hooks_list.rs#L396-L409).
The installer never grants trust. The fixture uses no account or existing
profile. The host registers the work and runs the hook with the same private
state directory. Each test thread is read-only.

| Case | Observed provider requests with either Code Mode setting |
| --- | --- |
| Host-supervised command | Two requests. The second contained the actual job ID and exit code 42. |
| External result | One request while the predicate was pending. A second request contained the new marker once. |
| Cancel during a 30-second polling interval | One request in total. The wait ended as `cancelled`. |
| Interrupt during checks | One request before interruption. An explicit follow-up turn recovered the same wait and made two requests, with one copy of the marker in the second. |

Codex invokes Stop automatically in these cases. The fixture counts HTTP
requests directly. Its scripted replies cannot establish model preferences
or verify sandbox registration. The [Linux probe](#wait-visibility) covers
the inaccessible runtime directory separately.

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

## Live Stop and native waits

The [opt-in Stop probe](../experiments/stop.py) uses a real local daemon,
a previously trusted **installed Open Wake 0.4.2** and `gpt-6.3-astra`
with Codex CLI 0.177.4 on Linux. Each trial starts a fresh read-only
thread. The harness registers the predicate on the host for that thread.
It generates a random marker only after the wait starts. The model first
replies `PENDING`, then returns the exact marker after one `hookPrompt`
in the same turn. The next Stop completes without another continuation.
A separate interruption test stopped the turn during predicate checks.
The harness verified stale ownership and explicitly started a follow-up
turn. Its Stop recovered the original registration and delivered once.

For comparison, two other threads each ran one read-only waiting command
with Code Mode requested off and on. A local provider separately verified
that the per-thread setting changes the offered tools. All paths checked
the same type of external file at 500 ms intervals. Publication was timed
from command or hook start. Latency ends at `turn/completed`.

| Wait | Path | Usage updates | Total tokens | Cached input | Output | Latency after publication |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| 2 s | Native | 2 | 35,864 | 17,836 | 67 | 2.598 s |
| 2 s | Code Mode | 2 | 35,894 | 17,838 | 80 | 2.195 s |
| 2 s | Host arm + Stop | 2 | 35,824 | 17,834 | 23 | 3.103 s |
| 35 s | Native | 3 | 54,017 | 35,787 | 114 | 2.170 s |
| 35 s | Code Mode | 3 | 54,009 | 35,781 | 114 | 1.736 s |
| 35 s | Host arm + Stop | 2 | 35,836 | 17,838 | 25 | 2.294 s |

Each row is one observation. Totals come from `thread/tokenUsage/updated`
and include the full thread context. These events do not directly count
provider requests. At 35 seconds, 17,949 of the 18,181 token difference
between native and Stop came from cached input. The two Stop trials used
5 and 65 local checks. The host registered waits outside model usage.
The prompts prescribed the actions, so this does not establish a general
cost reduction or autonomous tool selection. Live results do not qualify
the new binary or embedded skill. Test those separately with a reviewed
installation before release.

## Longer local check

In a separate pair of read-only live trials, the prompt included the checkout
skill text and asked for the result of a 75-second local script. It specified
no waiting tool. The script reported a random marker published at 70 seconds
and exited with 42. With Code Mode requested off and on, `gpt-6.3-astra`
ran one native command, returned the correct marker and exit code, and
generated two usage updates. The turns ended 6.642 and 6.746 seconds after
publication, including the last five seconds of the script. Neither turn
needed an armed hook. These two observations cover tool choice with explicit
guidance. Automatic skill discovery and real CI workloads remain untested.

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
uv run experiments/candidate.py
uv run experiments/cli_session.py
uv run experiments/lifetime.py
```

The following commands **use real account quota**. Each creates its own
ephemeral threads on a running local shared server. None accepts an existing
thread ID. The Stop tests require exactly one enabled, trusted user Stop
hook matching the executable on `PATH`. They create normal short-lived
condition records under the selected runtime directory. The comparison
runs six trials. The recovery case interrupts only its own test turn.

```console
uv run experiments/live.py --live
uv run experiments/stop.py --live
uv run experiments/stop.py --live --compare
uv run experiments/stop.py --live --recover
uv run experiments/stop.py --live --choice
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
