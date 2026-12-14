---
name: open-wake
description: Wait for durable CI, deployment or job results without repeated model calls. Also run long local jobs on hosts where detached processes survive tool exit. Use native waiting for short commands and sandboxed local work.
---

# Open Wake

Choose who owns the work before launching it. Keep one active wait per session.
Use `arm` and `run` only with a reviewed Stop hook that shares the tool's
permissions and state directory. If registration fails, check the job owner and use
native waiting without changing permissions or redirecting state.

- For existing work, use a fast, read-only, idempotent check of the actual
  job's terminal state. Exit 0 means ready. Exit 1 retries. Exit 2 or higher fails.
  Include failures in the terminal check and print a concise outcome.

  ```console
  open-wake arm --timeout 1h --poll-every 10s -- CHECK
  ```

- For local commands in Linux `workspace-write` or when process lifetime is
  unknown, use native execution. If Codex returns a session ID, keep it and
  collect the exit status with a long wait. Ending the turn alone does not
  arrange a wake. Do not relax sandbox permissions.
- Only use detached execution where jobs survive the launching tool's exit.

  ```console
  open-wake run --timeout 1h -- COMMAND
  ```

For a known job, use `open-wake attach JOB_ID` after a timeout or cancellation.
Use `open-wake jobs --active` to find live jobs. Never launch another copy
to recover a wait. If attach reports a known outcome, use it immediately.

After registering a wait, report the wait and deadline, then finish the
turn immediately. Do not poll or sleep. Add `--checkpoint-every` only for
requested progress reports. At a checkpoint the same wait remains active.

On wake, check the actual job exit code, signal or external outcome. A ready
check alone cannot establish success. For `run`, inspect only relevant excerpts
from the path returned by `open-wake logs`. Keep secrets out of commands and
output. Never perform actions or cleanup in a predicate.

Cancellation and timeout leave the job alone. If a wake is missing or a job's
outcome is unknown, inspect `open-wake status --json` and the job owner before
relaunching. Use `open-wake doctor` for setup issues and missed wakes. Have
the user review trust in `/hooks` if needed.
