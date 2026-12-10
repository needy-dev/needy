# Attachment recovery across control restart

Status: implemented with local automated evidence.
Evidence level: local automated regressions with a stand-in actor and real
native PTY, gRPC attachment boundary tests, and the selected live Linux ARM64
Docker/runc continuity and actor-loss cells below. No production deployment or
cross-machine creating-client continuity claim is made by this note.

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

Local HTTP/2 `ENHANCE_YOUR_CALM` failures are transport loss even when tonic
represents them as `ResourceExhausted`. The classification requires a local
error source and no producer diagnostic. An executor's actual capacity refusal
remains terminal. Runner error forwarding normalizes transport failures before
serialization removes their Rust error sources.

An attachment that exits on an unexpected error prints a copyable command to
attach to the same run or process. JSON diagnostics include that command in a
`checks` entry whose summary starts with `Resume`. The command retains the
selected configuration, context or address, credential-file reference,
read-only mode and attachment options; it never contains a bearer value.
An inherited connector without a saved context uses the existing non-secret
execution reference to retain its transport. Detach and cancelled reconnection
messages use the same scoped command. Recovery requests replay so the terminal
can redraw, even if the original invocation disabled replay.

The original failure reason and diagnostic facts remain available. An ended
stream without an observed process exit keeps exit 255 and an unknown outcome;
an actual process exit keeps its own exit code without an interruption diagnostic.
This recovery change does not increase HTTP/2 framing budgets or guarantee that
the underlying output-pressure condition cannot recur.

## Manual resume

`run create -it`, `run attach` and `proc attach` print a `resume:` command on
stderr before opening the attachment relay. This makes the command available
even if the client is later killed with SIGKILL, when no final output or cleanup
can run. `--quiet` and JSON diagnostics suppress this initial non-error message. A recoverable
disconnect or a viewer detach prints the command again after leaving raw mode.

The command uses the existing run or process ID and the originally selected
config/context, or direct address and credential-file reference. Credential
contents are never printed. Read-only attachments resume with `--read-only`.
Arguments are quoted for bash and zsh, including config paths with spaces,
quotes or brace characters. For example, with reserved values:

```sh
needy --config '/home/user/remote config.yaml' run attach RUN_ID --context remote
needy proc attach PROCESS_ID --address https://example.com --credential-file '/home/user/private credential'
```

These are attachment commands, not container creation commands. The original
runtime must still exist and the caller must still be authorized. The hint is
not a liveness guarantee after the client leaves.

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

The local automated [attachment regressions](../../../../crates/cli/tests/cli/attachments.rs)
exercise a real HTTP/2 `ENHANCE_YOUR_CALM` reset, scoped manual recovery for both
runs and processes, credential-file references, and valid JSON after a failed
reconnect. They execute emitted recovery commands and observe the original
process's exit. The [API client regressions](../../../../crates/api-client/src/error_test.rs)
also distinguish genuine capacity refusals and preserve recovery classification
through runner error serialization. These are local tests, not deployment or
cross-machine continuity evidence for the HTTP/2 follow-up.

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

The manual-resume regressions were first observed failing because no command was
available before client termination. They now execute the printed command with
the saved config/context and read-only mode, or with a direct address and
credential-file reference. A real native PTY test captures the hint before
SIGKILL, resumes the same PID and single start, and observes the original exit 7.
After this addition, the full default-Docker workspace suite passed 1,763 tests
with zero failures and one existing ignored test; all-target Clippy, formatting
and diff checks passed again.

Validation record on macOS ARM64:

- `cargo test --locked --workspace`, with an explicitly unavailable Docker
  endpoint and an open-file limit of 4096: 1,760 passed, zero failed, one
  pre-existing Docker-dependent test ignored.
- `cargo clippy --locked --workspace --all-targets -- -D warnings`: passed.
  Cargo reported the existing unused `prost-types` manifest dependency.
- `cargo fmt --all -- --check` and `git diff --check`: passed.

The first default-environment workspace run did not complete: three existing
container profile-check tests remained waiting in Docker-backed host/image checks.
That run was stopped and is not counted as passed. The Docker follow-up below
closes this gap without changing container-probe behavior.

## Docker follow-up

The [sanitized harness record](2026-12-09-control-restart-docker-evidence.json)
retains source identity, build hashes, exact command with reserved paths, the raw
report digest, and all selected check names and results.

Evidence source: runtime source at `2e21833`, tested on macOS ARM64
with the default OrbStack Docker engine, and on an isolated Linux ARM64 test
machine with Docker 29.1.3/runc and a non-root UID 501 control account. The
initial Docker record at `18936f6` was repeated after the manual-resume addition;
the linked record now includes the printed-command recovery check.

The host initially cached actor v0.0.42 while the current code requested
`ghcr.io/needy-dev/needy-actor:v0.0.44`. After explicitly pulling that image,
all 20 profile-check tests passed. The full default-Docker workspace run then
passed 1,760 tests with zero failures and one existing ignored test. Running that
Docker load test explicitly with `--ignored` also passed. The original stalled
run remains a historical incomplete attempt, not a passed check.

The Linux binaries were built from `git archive HEAD` through the canonical
`images/Dockerfile` `e2e` target. Transfer checksums matched, and the injected
guest used that same needy binary. The existing harness ran with `--no-prepare`
against these verified current artifacts; its missing-freshness-stamp notice is
not evidence of a different binary. No root control daemon or privilege bypass
was used.

| Selected existing e2e cell | Checks | Result |
| --- | --- | --- |
| `linux-container.runc/lifecycle/continuity` | 40 | Passed |
| `linux-container.runc/lifecycle/actor-loss` | 17 | Passed |

The continuity cell kept the original attached CLI across both SIGTERM and
SIGKILL control replacement. The same actor container, native PID, shell memory,
single start marker and single dispatch remained. Explicit stop removed the
original resources. The harness also captured the printed resume command before
killing a viewer, then executed that command and verified the same driving PID
and shell memory. Actual actor loss failed the original invocation without
creating a replacement actor. Both cells passed cleanup checks for processes,
containers, mounts and sockets; no selected cell was skipped or unavailable.

This evidence covers attachment recovery and runtime ownership. The continuity
cell still observes exit 255 from an interrupted routed exec stream; uninterrupted
exec, network and file streams remain the separate architecture slice. A remote
creating-client journey and a production upgrade were not run here.
