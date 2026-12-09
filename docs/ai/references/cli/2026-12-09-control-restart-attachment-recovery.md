# Attachment recovery across control restart

Status: implemented with local automated evidence.
Evidence level: local automated regressions with a stand-in actor and real
native PTY, plus gRPC attachment boundary tests. No deployed or cross-machine
continuity claim is made by this note.

## Contract

An established interactive attachment may reconnect after a graceful control
restart. The CLI stays alive, waits through control unavailability, and attaches
to the original run or process. It requests replay and the current terminal
dimensions so a terminal can redraw.

The control plane communicates restart through a structured diagnostic on the
existing ended-stream response. Human-readable shutdown text is not a recovery
signal. Full teardown, run stop, authentication failures, and genuine missing
targets remain terminal.

Recovery sends only Attach. It never repeats Start or previously sent input.
An execution with no observed exit remains an unknown outcome; ordinary exec
calls do not become automatically retried commands. An ended stream received
before the attachment became active is eligible only for attachment recovery,
never for repeating a creation or execution request.

## Boundaries

This slice improves attachment continuity, not uninterrupted transport.
Existing exec, network, and file streams can still end during control restart.
The holder and executors retain their existing resource lifetime rules.
Pipe replay remains bounded and does not promise exactly-once output.

The recovery protocol must preserve the distinction between an explicit control
detach and full daemon teardown. Older peers without the structured signal keep
their existing behavior; no shutdown-message compatibility heuristic is added.

## Implementation

Control detach emits `connection.control_restarting` in the existing
`ExecResponse.diagnostic` alongside `ExecEnded`. Full teardown retains an ended
response without that diagnostic. The API client retains the optional facts in
`Error::Ended`; `is_attachment_reconnectable` permits attachment recovery while
the error remains `Kind::Ended`, with no claim that a command never started.
An explicit ended frame remains terminal when its text is empty; transport EOF
is represented separately. An accepted run stop takes precedence over the
daemon-wide restart signal for that run's viewer.

The CLI refreshes local daemon identity from the originally selected protected
discovery directory. It does not reload the saved default context or credentials.
Missing discovery during a restart is transient; invalid discovery and a health
identity mismatch remain terminal unless discovery itself changed during the
connection attempt. Remote contexts retain their original transport selection.
After acquiring the exclusive publication lock, replacement control validates
and retracts any crash-left descriptor before serving its listener. This closes
the interval in which a genuine replacement could answer health checks while
discovery still named its predecessor. Invalid stale records fail closed.

Recovery restores durable process-to-executor lookup ownership before serving.
This avoids a false `process.not_found` while inventories are being rediscovered.
The cached ownership does not prove process liveness: the original executor still
decides whether an attachment exists and reports its real exit.
An undelivered runner Attach whose wait deadline expires reports
`runner.not_connected`, allowing later attachment recovery. Undelivered Start
retains `process.not_started`; waiting for an existing process does not authorize
repeating its creation.

Wire schemas and CLI flags are unchanged. Rust callers constructing or matching
`Error::Ended` and `ExecOutput::Ended` must account for the new optional diagnostic
field. Recovery from a graceful restart requires an updated client and control
daemon; old explicit shutdown responses retain their existing terminal behavior.

## Verification

Add behavioral regressions for an attached CLI surviving control restart and
reattaching to the same process, terminal end conditions, and ordinary exec's
unknown-outcome behavior. Exercise both the wire boundary and a real native
process under a control daemon with the existing stand-in actor fixture.
Run the affected suites, Rust formatting, and workspace compilation/lint checks.

Real actor and cross-machine claims require the existing `cargo xtask e2e`
harness. This note will distinguish local automated evidence from those claims.

The local restart regression was first observed failing at control detach. The
completed behavior test then kept the original CLI alive during a discovery gap,
replaced control, resumed input and output through the original native PTY, and
observed the original exit code 7 and a single process start. The wire regressions
also cover terminal ends, missing targets, and revoked access. The existing e2e
continuity scenario now keeps its original viewer through graceful and abrupt
control replacement, instead of launching a new viewer after each replacement.

Validation record on macOS ARM64:

- `cargo test --locked --workspace`, with an explicitly unavailable Docker
  endpoint and an open-file limit of 4096: 1,760 passed, zero failed, one
  pre-existing Docker-dependent test ignored.
- `cargo clippy --locked --workspace --all-targets -- -D warnings`: passed.
  Cargo reported the existing unused `prost-types` manifest dependency.
- `cargo fmt --all -- --check` and `git diff --check`: passed.

The default-environment workspace run did not complete: three existing container
profile-check tests remained waiting in Docker-backed host/image checks. That run
was stopped and is not counted as passed. No container-probe behavior was changed
in this slice. The real-actor e2e continuity cell was updated and compiled, but was
not executed on a real actor or cross-machine deployment in this session.
