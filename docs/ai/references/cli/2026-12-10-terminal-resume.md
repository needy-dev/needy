# Interactive terminal discovery and resume

Evidence level: local automated tests with real CLI processes, PTYs, two
isolated control services, native executors and an in-process runner; the
remote actor transport is checked with the existing bridge fixture. Real
cross-machine or hypervisor support is not asserted by those tests.

```sh
needy resume
needy resume --context example
needy resume --read-only
needy run attach
needy run attach RUN
```

`resume` queries saved control contexts and an already-running local control.
Each control discovers actor and executor terminals, including connected runners.
An explicit context or address limits discovery to that connection. Discovery
does not start a daemon, switch the saved context, create a process, or attach
to probe availability. `run attach` without an explicit or inherited run opens
the selected control's run picker when stdin and stdout are terminals; its
noninteractive selection rule is unchanged.

Type to search titles, names, contexts, runners, commands and IDs. Use arrows
to select, Enter to attach, Tab to inspect sources, Ctrl-R to refresh and Esc
to clear a search or leave. Ctrl-C leaves immediately. Results refresh every
five seconds and arrive per context. Selection follows the target's identity;
when it disappears, Enter cannot silently select the replacement row. Detach
uses the normal `ctrl-]` shortcut and returns to the shell, keeping the original
process running. An attachment failure returns to the picker with the error.
Detach hints retain the selected configuration and context/address. Termination
during the initial handshake or a read-only relay stops only the viewer.

Titles come from the terminal owner's existing window-title model. Programs
that never emit a title fall back to a supplied run name, command, or process
ID. A terminal title need not equal a program's internal conversation title.
Displayed remote text is bounded by terminal cell width and stripped of control
characters. The window title never replaces an explicitly assigned run name.

The control-only `ProcessService.ListTerminals` query returns explicit run or
process targets and per-source issues. Inventory has bounded concurrency and
deadlines; inaccessible sources are not represented as successful empty lists.
The whole inventory budget includes registry preparation and metadata lookup.
Cancelled runner/actor-bridge requests release their pending replies. Removed
or expired runner registrations are skipped; unseen active registrations are
reported as unavailable sources.
Actor and runner callers cannot enumerate terminals. Paired clients retain
their existing operator-level run/process permissions.

The selector restores raw mode, paste mode, cursor visibility and the alternate
screen before entering the existing attachment relay, on cancellation, on
termination signals, and on errors. The relay retains replay, clipboard,
read-only and established-attachment reconnection behavior. A target that exits
between discovery and attachment retains ordinary final-replay/exit semantics.

## Compatibility and intentional boundaries

- Older controls do not implement discovery and are shown with upgrade guidance.
  Older native guests/executors can still be listed, with fallback titles and
  creation-time ordering when they do not report the new metadata.
- Saved proxy commands must connect without interactive authentication. Discovery
  uses the normal shared mux and never falls back to inherited connector stderr.
  A disabled/unavailable mux is shown as a source failure; prepare the connection
  with `needy config context check`. Unpublished mux startup has its own timeout
  and cleans up the connector even after the picker leaves. Source details wrap
  long diagnostics so remediation remains readable. Normal direct-attach
  behavior is unchanged.
- RBEP endpoints currently do not negotiate `exec.hold`; their unheld processes
  are excluded. Image-edit sessions require separate finalization ownership and
  are intentionally excluded. Both deferrals are marked at their code sites.
- Discovery reads configured control services and their managed machines, not
  SSH configuration, arbitrary tmux sessions or exited conversation histories.
- Connections and credentials are resolved once per picker invocation. Local
  discovery may refresh a restarted control's protected descriptor; a global
  default-context change cannot redirect the selected attachment. The current
  inventory carries its concrete local control identity through Enter.

## Verification

The PR code at `7dd6c1f` was replayed onto `main` at `87e6e35` (the v0.0.46
base). Its fresh `cargo test --locked --workspace` run passed 1798 tests with
zero failures and one existing Docker-daemon ignore; workspace all-targets
checking, Clippy, formatting, Buf lint/generation and breaking checks passed.
The earlier raw captures retain their original build identity.
Upstream structured resume hints were preserved when resolving the overlap.

The executor regression first failed because a detached PTY reported no title
or activity metadata. It then passed while reading the first title without any
viewer, accepting input that changed the title to Chinese, and clearing it.

The control regression first failed with an empty terminal inventory. Current
behavior tests cover native targets, exclusions for pipes, ended/internal and
unheld processes, per-run actor inventory over the bridge, live runner metadata,
disconnected runner issues, and operator authorization at the gRPC boundary.

The CLI PTY flow starts two independent control processes with authenticated
saved contexts and same-title terminals, adds an unreachable context, searches
by source, attaches to the second terminal, exchanges input/output, detaches,
and checks the process is still running. It also verifies restored termios and
alternate-screen state. Other cases cover an empty run picker, old controls,
connector stderr isolation and termination during scanning. Model tests cover
recent-activity ordering and refreshes that remove the selected target.
Review regressions cover cancellation during the first attachment handshake and
read-only relay, a replaced local control, bounded/cancelled connector startup,
connection-qualified detach hints, full source remediation, named run-ID search,
unknown/removed runner registrations and abandoned unary requests.

The existing terminal harness's attach-later journey also exercises resume and
the actor's emitted title. That harness addition needs a current real actor
image/guest and is distinct from the local automated evidence above.

The current clean-source macOS VZ terminal harness was attempted: the guest
built successfully, but the base actor image failed to build with a Dockerfile
parse error (`unknown instruction`). The selected terminal cell was therefore
reported as not covered; it did not reach the real actor flow. Repairing that
image-build path is a separate candidate slice.
