# Actor session staging must stay off hybrid FUSE

**Status:** reproduced before the fix and verified on macOS Apple Silicon with
the `macos-vz` e2e harness, 2026-12-11. Source baseline:
`2f3eb7044a7c6e477df4aac903506dd75e7a2192` (Needy 0.0.48,
`boxide-fs` 0.1.9).

## Failure and ownership boundary

`TerminalService::exec` creates an independent actor program's session before
starting its process. `Sessions::create` synchronously creates clipboard and
attachment directories; dropping the session's `TempDir` also performs
synchronous cleanup. Attachment staging formerly lived at `/tmp/.attachments`.

With `host_fs.tmp: hybrid`, even an actor-local prefix under `/tmp` goes through
FUSE. The FUSE bridge schedules its work on the guest's Tokio runtime. A runtime
worker synchronously waiting for that filesystem can therefore prevent its own
FUSE reply from running. A single-vCPU guest makes the circular wait reproducible;
multiple concurrent requests can also occupy multiple workers.

```mermaid
flowchart LR
  R[ActorStart RPC worker] --> S[Synchronous session mkdir or cleanup]
  S --> F[Hybrid tmp FUSE request]
  F --> T[FUSE task on the same runtime]
  T --> R
```

The control daemon can still report the VM as running and its actor as ready
while the guest process service no longer answers. These status fields alone
do not prove process-service liveness.

Internal attachment staging now uses native `/run/needy/attachments`. This
removes FUSE from session creation and destruction. User-command `TMPDIR` and
hybrid `/tmp` sharing keep their existing behavior. The legacy `.attachments`
local-prefix rule remains for compatibility; a local prefix was never a bypass
around the FUSE mount.

Relevant implementation: `crates/core-actor/src/terminal/{mod,sessions,attachments}.rs`,
`crates/core-actor/src/guest/init/program.rs`, and
`crates/core-actor/src/fs/mod.rs`. The dependency's mount code captures
`Handle::current()` in `boxide-fs` 0.1.9 `src/client/mount/mod.rs`; its FUSE bridge
dispatches filesystem operations with `runtime.spawn` in
`src/client/fuse/bridge.rs`.

## Caller impact

No CLI changes. The same `needy run exec RUN --actor -T -- COMMAND` starts an
independent program, and `needy proc ls --run RUN -o json` lists processes.

No Protobuf or runner API changes. `ExecRequest.actor_start` (field 11),
`ExecRequest.stage_file` (field 10), and `StageFileResponse.path` (field 2) retain
their schemas. The returned absolute staging path changes from
`/tmp/.attachments/...` to `/run/needy/attachments/...`; clients must consume
the returned path, as the built-in terminal relay already does, rather than
construct it. The exported Rust `PASTE_DIR` constant changes value without a
signature change or removal. Per-program ownership, filename sanitization,
private permissions, byte limits and cleanup remain in effect.

The guest binary carries the fix. Existing VMs keep the binary injected at
creation; replacing only a client or control executable does not patch a live
guest. Roll out to newly created actors after existing sessions are drained.

## Behavioral evidence

The regression is the VM-only `actor-programs-hybrid-tmp` harness scenario. It
starts two independent actor commands concurrently, checks their distinct
stdout and exit codes, lists processes after session cleanup, checks that the
shared actor survives, and stops the run normally. It exercises both one- and
two-vCPU recipes with a native executor and a real hybrid `/tmp` mount.

Before changing production code, the one-vCPU test failed on the baseline
guest: both commands exceeded their 15-second deadlines, process listing
exceeded five seconds, and normal stop also timed out despite the ready status.
The failed run's cleanup check reported leftover processes; a subsequent check
found those test processes had exited asynchronously without extra signals.

Keeping the native client, harness and base image identical, changing only the
guest's staging path made the same one-vCPU cell pass, including normal stop
and all process, socket and mount cleanup checks. The final expanded run passed
all four selected cells: hybrid `/tmp` with one and two vCPUs, ordinary actor
programs, terminal `-t`, and terminal `-it` (the hybrid cases share one cell).
The daemon ran as a non-root user; no privileges or dropped filesystem features
were used to obtain the pass.

Build the native CLI, then let the harness prepare the guest and base images:

```sh
cargo build --locked --bin needy
cargo xtask e2e --needy "$PWD/target/debug/needy" \
  --only macos-vz/actor-programs --only 'macos-vz/terminal/**' \
  --parallel 1 --timeout 30 -o json
```

The captured controlled comparison used `--no-prepare` with an isolated work
directory containing the guest and base images. It reused the same prepared
ABI-1 base image and freshly
rebuilt the injected guest through `images/Dockerfile`'s `guest` target. Raw
machine-specific logs are kept outside the repository. Firecracker is included
in the regression matrix but was not executed on this macOS host. These results
prove this process-service deadlock and its fix; they do not establish that all
of an application's first-output latency comes from this cause.
