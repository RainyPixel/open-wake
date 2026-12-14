# Roadmap

## Delivery decision — keep Stop for now

The [App Server experiments](docs/app-server.md) confirmed that a second
client can deliver a result to the original interactive Codex thread. The
supervised job could not access that server in the Linux workspace-write test.
An interrupted turn can also lose an acknowledged queue item. Keep the
synchronous `Stop` hook as the single supported path. Avoid blind retries of
App Server messages, a permanent bridge and a second production adapter.

## Execution decision — preserve the owner of the command

Use native execution for sandboxed local work. Reserve detached `run` for
hosts where the supervisor survives tool exit. Use `arm` for work with an
independent owner. The [Linux process tests](docs/app-server.md#process-lifetime)
distinguish a live native command session from a completed launcher.

Before testing automatic wake, verify that tool and hook have compatible
permissions and see [the same registration](docs/app-server.md#wait-visibility).
A successful `arm` can be invisible to the hook. Do not search additional
directories for commands or broaden the hook's permissions. Test an actual
reviewed Stop hook with an externally owned job first. If local work also
needs automatic wake, test a foreground supervisor in a native session,
interrupted waits, long jobs and explicit terminal cleanup. Prefer native
waiting if the added mechanism does not improve measured outcomes. Do not
infer process lifetime from a PID, change sandbox permissions or start
another copy on an unknown result.

## Committed work

These priorities apply to either delivery path. See the [README](README.md)
for current commands and the [protocol](docs/protocol.md) for current behavior.

### 1. Verify the wait and simplify the core

- Keep fast Rust integration tests. Exercise real Codex with controlled model
  responses in CI. Periodically and before releases, use a real model to check
  tool selection, continuation and recovery without prompting it to use Open Wake.
- Compare native CLI waiting, Code Mode and Open Wake over short and long
  tasks. Measure model requests, actual token usage, wake latency and correct
  outcomes. Verify no model polling while waiting and no duplicate job launches.
  Publish results with the tested versions. Use them to guide the skill.
- Replace the internal `job-ready` command with direct job snapshots. Report
  the actual exit code or signal separately from wait status. Wake promptly
  with an unknown outcome if supervision or job state is lost.
- For read-only, idempotent predicates, use exit 0 for ready, 1 for pending
  and 2 or higher for failure. Fail on signals and launch errors. Stop after
  three consecutive check timeouts. Reset the count on a normal check.
  Enforce the overall deadline throughout.
- Make cancellation responsive even during long poll intervals. Cancel silently.
  Report a timeout at the deadline unless a job outcome is already available.
  Neither operation terminates the command.
- Keep one active wait per session. Preserve ownership checks, recovery of
  pending results and predicate cleanup. Test killed supervisors, corrupted
  state, disappearing working directories and interrupted delivery.
- Keep the skill short and bound the whole continuation. Omit command lines and
  repeated paths. Keep logs on disk. Use checkpoints only for requested
  progress reports. Keep troubleshooting in `doctor` and the docs. Test that
  agents stop polling after registration without blocking diagnostic commands.
- Make JSON output consistent, including an empty `status`. Remove legacy
  condition and lease readers, migrations, transitional cancellation states
  and aliases. Reject unknown formats explicitly and preserve existing logs.

### 2. Recover jobs and manage history

- Add `jobs` with an active filter and `attach JOB_ID` to resume observation
  after cancellation, timeout or restart. Return known results immediately.
  Treat an existing wait for the same job as a no-op. Never relaunch a job on
  attach or replace a different active wait.
- Add explicit age-based `gc` with a dry run showing counts and bytes. Remove
  whole records only for confirmed completed jobs. Exclude active waits,
  uncertain outcomes and concurrent attachments.
- Keep `doctor` offline and focused on installation, current state and the
  attached job. Move the full history scan to `jobs`. Preserve user and project
  setup, explicit trust and safe uninstall. Protect locally edited skills.

### 3. Simplify distribution and qualify releases

- Use one versioned installer for installation and upgrades. Retire the separate
  self-updater and cached release notices. Verify checksums, signed provenance
  and binary version before replacement. Test interrupted and offline upgrades.
- Install and run the packaged archives on Linux and macOS, both x86-64 and
  ARM64. Verify published assets and uninstall in isolation.
- Qualify the CLI against the last verified and latest Codex versions. Document
  the measured benefits, supported environments and delivery limits. Distinguish
  local writes, host acceptance and observed continuation.

## Deferred until there is evidence of demand

- Grouped waits with one deadline and one wake, job termination through a live
  supervisor, automatic retention, log rotation and disk budgets.
- Other agents, shell completions, macOS notarization and package channels.
  Consider an adapter interface only after a second working integration.

## Out of scope

- A Codex orchestrator, command interception, terminal input injection or a
  permanent Open Wake daemon. Job status comes from the supervisor or a
  durable external source. Predicates must never perform deployment or cleanup.
- Independent wake queues, adaptive checkpoints, a predicate language, a public
  event stream, telemetry or estimates of tokens saved per job.
- Backward compatibility, Windows support and standalone man pages.
