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

The [live Stop comparison](docs/app-server.md#live-stop-and-native-waits)
confirmed delivery with host registration and recovery on the next turn
after an interruption. At 35 seconds most of the token difference came
from cached input. Keep native waits for local work. Revisit a foreground
supervisor only if realistic workloads demonstrate a material benefit.
Do not infer completion from a PID, relax permissions or launch a second
copy on an unknown result.

## Committed work

### Implemented in this branch

- Read job snapshots directly. Separate wait status from exit codes, signals
  and lost supervision. Keep evidence through interrupted delivery.
- Use predicate exits 0 for ready, 1 for pending and 2+ for failure. Enforce
  the deadline and three consecutive check timeouts. Check cancellation
  during long polls and active checks. Bound the complete wake to 4 KiB.
- Require current formats. Return JSON null for an empty status. Reject an
  inaccessible configured runtime directory instead of registering elsewhere.
- Recover jobs through `jobs` and `attach`. Provide explicit age-based `gc`
  with preview and exclusion of active waits and uncertain results.
- Keep doctor offline and focused on the installation and current wait.
  Preserve local skill edits. Use one installer for new installs and upgrades.
- Add CI coverage for Codex with a local provider, release archive smoke
  tests on four native runners and signed provenance verification. The
  release workflow still needs a real run.

### Before release

1. Exercise the candidate as an explicitly reviewed hook in a disposable
   profile. Test external work with compatible permissions, the sandbox
   rejection path, cancellation and interrupted delivery. Confirm the
   job and hook use the [same state](docs/app-server.md#wait-visibility).
2. Repeat the [live tests](docs/app-server.md#reproduce) on the last verified
   and latest Codex releases. Include unprompted tool selection on realistic
   jobs, a longer workload and provider request counts where observable.
   Check for duplicate launches and model polling. Keep diagnostic commands
   available. Record usage, latency, success and failures separately.
3. Run CI and the native package matrix. Verify a signed release, upgrades
   and uninstall on Linux and macOS, x86-64 and ARM64. Follow the
   [release procedure](docs/releasing.md). Unsigned v0.4.2 archives cannot
   exercise the positive installer path.

See the [README](README.md) for current commands and the
[protocol](docs/protocol.md) for ownership and failure handling.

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
