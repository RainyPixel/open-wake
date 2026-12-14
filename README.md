# open-wake

[![CI](https://github.com/RainyPixel/open-wake/actions/workflows/ci.yml/badge.svg)](https://github.com/RainyPixel/open-wake/actions/workflows/ci.yml)
[![Release](https://github.com/RainyPixel/open-wake/actions/workflows/release-please.yml/badge.svg)](https://github.com/RainyPixel/open-wake/releases)

`open-wake` lets Codex CLI wait for local work between model requests. It can
run a command under a detached supervisor or observe an existing durable
condition. Codex resumes when the work finishes, reaches its deadline, or
hits an optional progress checkpoint.

It uses the Codex `Stop` hook instead of terminal input injection. The wake-up
path is therefore the same in a plain terminal, zellij, tmux, or another
terminal multiplexer.

Codex CLI is the only supported agent. The [roadmap](ROADMAP.md) separates
planned changes from the [App Server experiment](docs/app-server.md). The
experiment is isolated from the installed hook.

## Why

Repeated model-side polling wastes tokens and fills the conversation with
status output. `open-wake` moves that wait into a local hook process:

1. The agent starts a local job with `open-wake run`, or arms a cheap predicate
   for work owned by an external supervisor.
2. The agent finishes its response.
3. Codex invokes the synchronous `Stop` hook.
4. `open-wake` checks local state until it is terminal, reaches a checkpoint,
   or times out.
5. The hook asks Codex to continue the same task with bounded evidence.

The hook polls locally. Each continuation is bounded to 4 KiB including
the outcome, label and evidence. Command arguments and full logs stay out
of the generated prompt. See the [live comparison](docs/app-server.md#live-stop-and-native-waits)
for observed token usage and the limits of these measurements.

## Requirements

- Linux or macOS
- Rust 1.88 or newer to build from source
- Codex CLI with hooks support

## Install

Use the same [installer](install.sh) for installation and upgrades on
Linux or macOS, x86-64 or ARM64. It requires an authenticated GitHub CLI
with `gh attestation verify` support for source refs and digests, `tar`,
and either `shasum` or `sha256sum`. Review the script before running it.

The installer verifies the provenance of both the archive and `SHA256SUMS`
against the release workflow on `main` and the commit behind the tag.
It checks the archive digest and binary version before atomically replacing
the executable. With a scope, it previews setup before replacement and
applies setup afterwards. A later configuration error may require rerunning
setup. The binary and configuration are separate writes.

For signed releases, run the reviewed installer from the checkout.
Omit `--version` to resolve the latest release once. If you have an older
installation, [prepare for the upgrade](#upgrading-existing-installations)
first.

```console
sh ./install.sh --scope user
```

The installer rejects unsigned archives, including v0.4.2. To build this
checkout from source, use Rust 1.88 or later.

```console
cargo install --path . --locked
```

<!-- x-release-please-start-version -->
The version of this checkout is `v0.5.0`. To pin a signed release, supply
its tag with `--version`.
<!-- x-release-please-end -->

If you built from source or installed without a scope, choose one setup scope.

```console
# Writes the project hook/skill and enables that hook in the user Codex config.
open-wake setup --scope project

# Writes the user hook/skill and enables that hook in the user Codex config.
open-wake setup --scope user
```

Project setup uses `open-wake hook`, so every contributor using the checked-in hook must have the
binary on `PATH`. User setup records the current executable's absolute path.

Setup merges its `Stop` entry with existing hooks and is idempotent. It enables
the hooks feature and the exact installed hook in the user's Codex
`config.toml`, while preserving other hook state and any existing trust hash.
It installs a standalone Codex skill rather than editing `AGENTS.md`; the skill
teaches the agent when and how to arm a condition. Use `--dry-run` to preview
writes and `--json` for a machine-readable report.

Restart Codex after setup. Open `/hooks`, verify that the hook is enabled,
review the exact command, and trust the installed definition if Codex requests
review. Setup never grants trust silently.

## Upgrading existing installations

This checkout requires version 4 conditions, version 2 hook leases and
version 2 job specifications. There is no automatic migration.

When upgrading from v0.4.2 or earlier, finish all waits and stop the old
hooks first. Archive the old private condition directory outside its active
path, or configure a fresh private `OPEN_WAKE_STATE_DIR` for both the CLI and
the hook. Check the directory with `doctor`. Even a completed old condition
can block `arm` and `Stop` in its thread and prevent `gc` across threads.

Keep the job history and logs separately. Old jobs are reported as
unavailable and excluded from garbage collection.

Setup records checksums of the two installed skill files. Local changes
and unrecognized files are preserved. Setup and uninstall report
`retained_modified` and exit nonzero when review is needed. If an earlier
installation has a different skill without a receipt, review it and move
it aside before upgrading. No trust decision is granted by setup.

## Doctor

```console
open-wake doctor
open-wake doctor --scope project
open-wake doctor --scope user --json
```

Without `--scope`, doctor checks every detected installation. When the
project and user share a hook file, as in the home directory, doctor checks
it once using the installed command to identify its scope. Use `--scope` to
check a specific installation even if it is missing.

Doctor works offline. It checks installation, hook configuration and saved
trust, the embedded skill, directory access, the current wait and its attached
job. It exercises the handler in isolation. A saved trust decision can become
stale. Only an observed Stop event confirms host invocation.

An expired registration with zero attempts indicates a missed hook. A stale
watcher can be recovered on the next Stop. For an invalid lease, inspect the
owner and pending result first. Use `jobs` to inspect the full history.

## Polling and checkpoints

The public API deliberately separates two different intervals:

- `arm --poll-every` invokes a local read-only predicate. It never creates a
  model request.
- `--checkpoint-every` on `run`, `arm` and `attach` requests a model-visible progress update.
  Omit it when only terminal completion or timeout matters.

Checkpoints must be at least one minute and shorter than the overall timeout;
values below five minutes produce a warning because they can reintroduce
model-side polling. After a checkpoint, the next checkpoint is never scheduled
past the overall deadline. If a predicate check crosses both a checkpoint and
the deadline, the terminal timeout takes precedence unless an attached
supervised job already has a recorded terminal result or stale supervisor
state. The former `--interval` and `--check-every` names are not accepted as
aliases. `run` has no public local polling interval: supervisor result detection
is an implementation detail.

## Run a local job

Choose the execution path **before** starting the command. Both `arm` and
`run` need a reviewed Stop hook with compatible permissions and access to
the [same condition state](docs/app-server.md#wait-visibility).

| Environment | Recommended action |
| --- | --- |
| Local work in Linux `workspace-write`, or uncertain process lifetime | Use native Codex execution. If the tool yields a session ID, retain it and collect the result with a long wait. |
| A job already owned by CI, a service or another durable system | Use [`arm`](#observe-externally-supervised-work) against that job's terminal state. |
| A Unix host where detached processes survive tool exit | Use `run` for a small local command when a hook continuation is useful. |

In the [Linux lifetime experiment](docs/app-server.md#process-lifetime),
returning from the launching shell terminated the detached supervisor and
its child despite a successful startup report. A native session survived
the end of the turn, but explicit terminal cleanup stopped it. A native
session ID alone does not schedule a wake. If the outcome is uncertain,
check the job owner before starting another copy.

On a host that supports detached work, launch the command and arm the wait
together.

```console
open-wake run \
  --label "release build" \
  --timeout 1h \
  -- cargo build --release
```

`run` returns after the detached supervisor acknowledges startup. If that
acknowledgement fails after the condition is armed, `run` cancels the condition
and retains the failed job record instead of leaving the session occupied. The
launcher's exit does not mean the job finished. The job's stdout and stderr
share one persistent log. Print its absolute path with:

```console
open-wake logs
open-wake logs JOB_ID
```

`logs` intentionally has no tail, search, or follow mode. Use native tools on
the returned file, for example `tail -n 200 "$(open-wake logs)"` or
`rg 'error|warning' "$(open-wake logs)"`. This keeps large output outside the
model context and avoids duplicating standard system tools.

At each `--checkpoint-every` checkpoint, the same job and condition remain
active. Inspect the log, then finish the turn normally to keep waiting. There is no
`continue` command and the job is never restarted. `open-wake cancel` makes the
condition terminal immediately, releases the session for another condition,
and disables future wake-ups. It deliberately does not terminate the command.
Inspect the attached job before using `run` again so a cancelled job still in
progress is not duplicated accidentally.

A completed command wakes Codex with its exit code or signal. The wait
status describes observation. A nonzero job exit can have a successful wait.
In `status --json`, inspect `job_outcome` for the recorded exit code, signal
or `"unknown"`. The current `job_status` may change after a timeout.
Missing job state or a stale supervisor warrants checking the job owner
before another launch. Cancellation and timeout leave the job running.

## Recover a job and manage logs

```console
open-wake jobs --active
open-wake jobs --json
open-wake attach JOB_ID --timeout 1h
open-wake gc --older-than 30d --dry-run
open-wake gc --older-than 30d
```

`attach` observes an existing job without restarting it. It returns a known
result immediately. For a live job, use its original state directory. A
second attachment in the same session preserves the first deadline. A
different active wait blocks a new registration. Wait for startup confirmation
before attaching. A lost supervisor or failed launch gives an unknown outcome
and a nonzero CLI exit. Inspect the owner before deciding what to do next.

The first GC command previews eligible IDs, counts and bytes. The second
**deletes the selected records and their logs**. Each run evaluates eligibility
anew using time since completion. Active waits, other state directories,
unconfirmed outcomes, incomplete records and unexpected files are excluded.
Unreadable condition state stops collection. No automatic cleanup runs.

## Observe externally supervised work

Use a fast, read-only, idempotent predicate. Exit `0` reports a terminal
outcome, including a failed external job. Print that outcome. Exit `1` means
pending. Exit `2` or higher, a signal, a launch error or three consecutive
check timeouts fail the wait. A normal check resets the timeout count.

```console
open-wake arm \
  --label "release build" \
  --timeout 1h \
  --poll-every 10s \
  --check-timeout 5s \
  -- sh -c 'test -f target/release/my-app'
```

Use `arm --json` for a registration receipt without the predicate arguments.
After `arm` succeeds, the agent should tell the user what it registered and end
the turn immediately. It must not poll `status` in that turn.

Useful lifecycle commands:

```console
open-wake status
open-wake status --json
open-wake logs
open-wake cancel
open-wake uninstall --scope project
```

An empty `status --json` returns `null`. Otherwise `status` reports the condition and watcher-lease health when its record
is readable. If an attached job record is missing or corrupt, JSON output
includes `job_error` instead of hiding the condition behind a command failure.
For a live or interrupted hook, `watcher` also reports the Codex turn ID, hook
phase, phase/check timestamps, parent PID, and process group. A stale watcher in
phase `checking` means the hook disappeared while a predicate was in flight;
phase `delivering` means a continuation had already been durably prepared.

One condition can be active per Codex session. Both sides must select
the same private directory. The order is `--state-dir`, `OPEN_WAKE_STATE_DIR`,
then `$XDG_RUNTIME_DIR/open-wake`. Only when the runtime variable is absent
or empty is `/tmp/open-wake-$USER` used. An inaccessible configured runtime
directory fails registration. A tool-only override cannot change the hook.
Compare the `condition_state` directory in `doctor` in both environments.
Use native waiting if permissions differ. Never let a more privileged hook
execute predicates supplied through sandbox-writable state.

State transitions use a per-session process lock, a
condition generation ID, and a hook-owner lease with a heartbeat. Only one
fresh hook lease may drive a generation; if Codex interrupts that hook, the
next Stop invocation can recover the same `waiting` condition after its lease
becomes stale. An old hook or failed launcher cannot overwrite, cancel, or
share predicate output with a replacement condition. Continuations use a
two-phase delivery record: success, timeout, failure, and checkpoint evidence
remain pending until the hook response has been written and flushed to Codex.
If the hook disappears first, the next Stop invocation retries the same bounded
continuation without rerunning the predicate.

Supervised job records and full logs persist under
`$XDG_STATE_HOME/open-wake/jobs` or `~/.local/state/open-wake/jobs` when the
selected location is writable. Otherwise they fall back to
`/var/tmp/open-wake-$USER/jobs`, keeping potentially large logs out of `/tmp`.
Override that location with `OPEN_WAKE_JOB_DIR` or `--job-dir`; explicit
overrides are strict. Only explicit `gc` removes completed records.

## Choosing the execution authority

`run` is a small local Unix supervisor, not a deployment orchestrator. Use the
platform's real authority for system services, Kubernetes, CI, remote builds,
deployments, and production jobs. For those, use `arm` against durable status
or a purpose-built read-only status script.

## Safety boundary

The `Stop` hook may invoke a predicate many times with the agent's local user
permissions. Never put credentials in predicate arguments or output, and never
use a predicate that mutates production, retries an action, or performs cleanup.
Each predicate runs in its own process group; a per-check timeout kills the
whole group to avoid leaked descendants. A short-lived guard in a separate
process group also kills the active predicate group if the hook process alone
terminates abruptly and the guard remains alive. Host-wide process-tree or
cgroup termination is outside this fallback's control.

Open Wake currently relies on the synchronous Stop hook to request a
continuation. If Codex terminates the hook during a check, `open-wake` can
retain diagnostics, reap the predicate, and recover on a later Stop invocation.
The hook cannot restart a completed turn. A successful response write confirms
local delivery only. See the [failure boundaries](docs/protocol.md#wake-lifecycle).

Condition and job directories are private (`0700`) and their records/logs are
`0600`. The on-disk job log is complete and currently has no automatic size
limit or retention policy, so choose its state directory with available disk
space in mind. Command arguments and combined output are persisted; do not put
credentials in either. Setup refuses to
replace a symlinked hook file. Uninstall removes only the managed hook entry and
unchanged embedded skill files; locally modified skill files are retained and
produce a non-zero exit.

The protocol and ownership invariants are documented in
[docs/protocol.md](docs/protocol.md).

## Development

```console
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --locked
sh tests/installer.sh
cog check --from-latest-tag
lefthook validate
```

Run `lefthook install` once per clone to enable the local formatting,
Conventional Commit, clippy, and test gates. Release Please owns version bumps,
`CHANGELOG.md`, tags, and GitHub Releases; Cocogitto is validation-only in this
repository.

`open-wake` is licensed under the MIT License.
