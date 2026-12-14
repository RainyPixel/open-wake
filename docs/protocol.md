# Protocol and invariants

This describes the installed Stop hook. The [App Server experiment](app-server.md)
runs separately and does not change this protocol.

## Wake lifecycle

`arm` writes one versioned condition record keyed by `CODEX_THREAD_ID` and
returns. When Codex is about to stop, the configured `Stop` hook reads the hook
event from stdin. If the session has no active condition, it returns `{}` and
does not affect Codex.

For an active condition, the hook transitions it from `armed` to `waiting` and
acquires a private hook-owner lease. It checks the external predicate or reads the attached job snapshot until
a terminal state or a configured checkpoint is reached.

| State | Meaning | Codex continuation |
| --- | --- | --- |
| `succeeded` | Predicate ready or job exit code or signal recorded | Yes |
| `timed_out` | Overall condition deadline elapsed | Yes |
| `failed` | Check failed or job outcome unknown | Yes |
| `cancelled` | User requested cancellation | No |

A recurring checkpoint produces a continuation but is not terminal. The
condition records the checkpoint and a pending notification while it remains
`waiting`. After the response is written and flushed to Codex, the hook
acknowledges delivery, transitions the condition back to `armed`, and keeps its
original deadline. The next checkpoint is capped at that deadline instead of
drifting past it. When that agent turn stops, the next hook invocation resumes
checking the same predicate. For `run`, the detached command is never launched
again.

A `waiting` record is not by itself proof that a hook is alive. Its lease
contains the condition ID, unique owner ID, PID, and heartbeat
time. Version-2 leases also record the Codex turn ID, current phase, phase and
check timestamps, parent PID, and process group. The owning hook refreshes the
heartbeat while waiting. Liveness requires a
recent heartbeat and an existing owner PID; PID liveness is checked without
delivering a signal. The current writer refreshes every second and treats a
heartbeat older than five seconds as stale. If Codex interrupts the process, a
later Stop invocation may acquire the stale lease and continue the same
condition without resetting its ID, attempts, deadline, or checkpoint count.
An explicit operator `turn_aborted` is an expected source of this recovery
path, not a predicate or open-wake failure.
A missing lease allows takeover. Invalid or unsupported lease data stops
takeover and is reported as an error by `doctor`.

`cancel` is idempotent on a cancelled wait. It releases the session immediately
without requiring another Stop. The hook checks ownership during long sleeps
and in-flight predicates at roughly one-second intervals. A cancelled wait
cannot commit a notification. Ending a wait leaves supervised work alone.

The continuation is the standard Stop-hook response:

```json
{
  "decision": "block",
  "reason": "open-wake: condition met after 2s (3 checks). Last exit code: 0."
}
```

The [Codex Stop contract](https://learn.chatgpt.com/docs/hooks) lets a hook
request continuation of the current turn using `block` and a reason.
Before that response is emitted, the result is stored as a pending notification
without making the condition terminal. A successful stdout write and flush is
the local acknowledgement that commits `succeeded`, `timed_out`, `failed`,
or the checkpoint's return to `armed`. If the hook dies before delivery, a
later Stop invocation returns the same pending notification without running the
predicate again. A delivered terminal record is inactive, so a later `Stop`
event returns `{}` rather than creating another continuation.

A successful flush only confirms a local write. Codex can still stop before
the model sees the result. Conversely, an interruption after the flush but
before the state commit can cause the next hook to repeat the notification.

## Ownership

The condition authority is local durable state, not a terminal pane. Terminal
multiplexers are outside the protocol.

Every read-validate-write transition is serialized by a per-session lock. Only
one fresh hook lease may drive a `waiting` generation. Hook updates require the
condition ID and owner ID they started with; predicate output is
condition- and owner-scoped, so overlapping predicates from a stale hook and
recovery hook cannot remove or overwrite each other's temporary output. A
delivery acknowledgement additionally has to match the lease's hook PID and
Codex turn ID, so an obsolete turn cannot commit a recovered notification.

Only version 4 conditions and version 2 owner leases are supported. Each
condition contains either a predicate command or a job reference. Its
pending notification preserves the observed evidence through redelivery.
The counter of consecutive predicate timeouts survives checkpoints.

A version 2 `job.json` contains the canonical state directory and log path.
The supervisor publishes a heartbeat, `output.log` and an atomic version 1
`result.json`. The launcher acknowledges the first heartbeat or terminal
result. It holds the job directory lock from before supervisor launch until
it accepts startup or stops the unconfirmed supervisor. The supervisor
publishes the first heartbeat before crossing this lock to start the child.
A launch report confirms supervision only. After spawn, a failed PID update
or heartbeat refresh cannot end the supervisor's wait for the child.
Refreshes continue at the normal interval. A confirmed exit code or signal
wins over a stale heartbeat, even on a late Stop. A failed supervisor, unreadable job state or heartbeat older
than five seconds produces `failed` with `job_outcome: "unknown"`. This does
not establish whether the child stopped. A deadline reached while the job
is still pending gives `timed_out`. No observation starts a new job.

## History and collection

`run` registers its wait before starting the supervisor. A new `attach`
requires confirmed startup, the original private state directory and a free
session. An existing active wait for the same job keeps its deadline. Known
terminal results can be read without acquiring a new wait. Different sessions
may observe the same job.

A lock on the canonical job root serializes registration with `gc`. When
both locks are needed, acquire the history lock before the session lock.
Collection selects complete records with a known exit code or signal older
than the requested age. It then reads the matching state directory to exclude
every active wait, including pending delivery. Unreadable conditions stop
collection before deletion. Unexpected directory entries, links, incomplete
jobs and unsupported job formats are skipped. Dry runs use the same checks.
Byte totals count file lengths. A sweep is not a transaction across jobs.

## Installation

Setup owns exactly one command handler identified by the status message
`open-wake: waiting for armed condition`. It may replace or remove that handler
but preserves other hook events, groups, handlers, and top-level JSON fields.

The skill installer records checksums of the two known files in
`.open-wake.json` to detect local edits. These checksums carry no trust
decision. Setup and uninstall preserve modified or unrecognized files.

## Timing

The installed synchronous Stop hook has a seven-day timeout. An armed condition
must be at least 60 seconds shorter, leaving time for hook startup and result
delivery. Each predicate also has a shorter independent check timeout. Overall
deadline accounting includes predicate execution and `--poll-every` intervals.
Model-visible `--checkpoint-every` values must be at least one minute and
shorter than the timeout; values below five minutes produce a warning.

## Failure boundaries

- A missing or inactive condition is a no-op.
- A `waiting` condition with a fresh lease is ignored by another hook. A stale
  lease is recoverable by the next Stop invocation.
- A prepared continuation remains pending until its JSON response is written
  and flushed. Stale takeover retries pending evidence without another check.
- Predicate exit `0` means ready and `1` means pending. Other exit codes and
  signals fail the wait. Three consecutive check timeouts also fail it.
  A completed check resets the streak.
- Failure to start or observe a predicate wakes Codex with `failed` evidence.
- Failure to acknowledge a `run` supervisor cancels its newly armed condition
  by generation ID and retains the failed job record for inspection. A stale
  launcher cannot cancel a replacement condition.
- Overall timeout wakes Codex with the last bounded predicate result. If a
  supervised job already has a recorded terminal result or stale supervisor
  state, that evidence takes precedence over a late timeout check. Otherwise
  any predicate result observed at or after the deadline becomes `timed_out`,
  even when a checkpoint also became due during that check.
- Cancellation releases the session immediately without waking another agent
  turn. An in-flight predicate group is stopped on the next ownership check.
  Its result cannot overwrite the cancellation or a replacement condition.
- Cancellation stops notifications, not the supervised command.
- Callers must inspect an attached job before launching another supervised
  command after cancellation.
- Replacing the inactive condition record causes the older hook invocation to
  stop without acting on the new record.
- Predicate stdout and stderr share one private file; only the last 4 KiB can be
  read. The entire continuation, including the header, is limited to 4 KiB
  of UTF-8. Its generated text omits command arguments and log paths.
- An active predicate is watched by a process in a separate group. Death of the
  hook process alone closes its private control pipe, causing a surviving guard
  to kill the predicate group instead of leaking it. A host-wide process-tree
  or cgroup kill can also terminate the guard and is outside this fallback.
- If the Codex host kills a hook before any notification is prepared, only a
  later Stop invocation can recover the wait. The installed hook cannot start
  a new turn after Codex has completed the original one.
- Supervised command stdout and stderr share a persistent, unrestricted disk
  log. `logs` returns only its absolute path so callers can use native bounded
  readers and search tools.

## Trust boundary

Setup enables the hooks feature and the exact installed hook state, but it does
not grant trust silently. Codex users must review the discovered hook command
in `/hooks` and trust it if requested. Project hooks additionally depend on the
repository's `.codex` configuration being trusted by Codex.
