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
- Exercise [automatic Stop with the candidate](docs/app-server.md#automatic-stop-with-the-candidate)
  on Codex 0.177.4 in CI with both Code Mode settings and a local provider.
  Verify job exit, external delivery, cancellation and interruption recovery.
  Separately test Linux sandbox registration failures and [longer local
  tool selection](docs/app-server.md#longer-local-check).
- Share the four native archive builds between CI and release. Run the
  installer, replacement, Stop and uninstall tests with simulated GitHub
  responses. Reserve attestation and publication for the release workflow.

### Before release

1. Run a realistic external job with the candidate in a separately reviewed
   live profile. Check skill discovery, tool choice, duplicate launches,
   polling and delivery. Keep account usage separate from local provider
   request counts. Repeat on the latest Codex if it differs from 0.177.4.
2. Confirm CI on the release commit. Follow the [release procedure](docs/releasing.md)
   to verify genuine signed downloads, upgrades and uninstall on Linux and
   macOS, x86-64 and ARM64. Unsigned v0.4.2 cannot exercise provenance
   verification on a successful installation.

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
