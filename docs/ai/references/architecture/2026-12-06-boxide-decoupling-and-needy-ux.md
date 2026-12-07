# Boxide Decoupling & End-User Needy Roadmap

**Status**: Proposed architecture & active execution tracker (updated 2026-12-07)
**Scope**: Separating `needy` into orthogonal repositories under the `boxide` organization (`boxide`, `boxide-run`, `f3`) and a lean, end-user-facing `needy` product.

---

## 1. Design Goal: Four Orthogonal Repositories

`needy` reached **~178k LOC** (~103.5k prod Rust, ~62.8k test Rust at `c275f90`) by combining four distinct concerns inside one workspace:

1. **Wire protocol & execution sessions** (`boxide/boxide`) — *"Once a box is running, how do you multiplex sessions and exec/PTY over a byte channel?"*
2. **Remote filesystem** (`boxide/f3`, provisional name) — *"How do you expose and mount a host filesystem safely and fast across WAN/sandboxes?"*
3. **Container & VM boot layer** (`boxide/boxide-run`, crate `boxide_run`, binary `runbox`) — *"How do you prepare boot media and start/stop a box across architectures?"*
4. **End-user product & policy** (`needy`) — *"What runs inside the box, how do commands route, and how do users operate it?"*

Splitting along these four seams removes **~45–55% (~45k–56k Rust LOC)** of low-level plumbing from `needy` while making each `boxide` repository independently reusable.

```mermaid
flowchart TD
  needy["needy (End-User Product & Policy)\nprofiles, routing rules, workspaces, CLI, reports, needy-chaos"]
  runbox["boxide/boxide-run (crate: boxide_run, bin: runbox)\ncontainer & VM boot drivers, OCI/VM image materialization, minimal guest init"]
  f3["boxide/f3 (provisional name)\nHostFs server (Linux/Unix/Windows), confinement, FUSE3 client & caches"]
  boxide["boxide/boxide (Protocol & Exec Sessions)\nRBEP v1 proto, framed sessions, PTY/exec & relay, TS SDK"]

  needy -->|"BootSpec -> RunningBox { channels, wait, stop }"| runbox
  needy -->|"remote FS mounts"| f3
  needy -->|"exec / PTY sessions"| boxide
  f3 -->|"RBEP v1 FS frames"| boxide
  runbox -.->|"exposes vsock / UDS / byte transport"| boxide
```

---

## 2. Target Repository Topology

### 1. `boxide/boxide` — Protocol & Execution Sessions

Owns the canonical wire protocol and framed byte-stream session/exec layer, with **zero knowledge** of Firecracker, Docker, Apple Virtualization, or OCI images:

- **Wire protocol & sessions**: `boxide-proto` (`rbep.v1`), `boxide-rbep` (framed flow-controlled sessions), and TypeScript SDK (`@boxide/protocol-rbep`, `@boxide/remote-exec`, `@boxide/remote-fs`, `boxide-js`).
- **Remote execution**: `boxide-exec` (cross-platform PTY/pipe process host with replay/detach + terminal/clipboard relay).
- **Current `needy` sources to migrate**:
  - `proto/rbep/v1/`, `crates/api-proto/src/gen/rbep/`, `crates/api-client/src/endpoint/` (~4,370 LOC)
  - `crates/core-executor/src/process/`, `crates/core-executor/src/relay/` (~5,220 LOC)

### 2. `boxide/f3` *(provisional name)* — Standalone Remote Filesystem

Owns the entire cross-machine / cross-sandbox remote filesystem stack as an independent repository (depends only on `boxide-proto` for `rbep.v1` FS frames):

- **Server side**: `HostFs` (confinement, case-sensitivity, platform backends for Linux/Unix/Windows, and future `FSEvents`/`inotify` change-notification push).
- **Client side**: Linux FUSE3 client (`fuse`, `hybrid_tmp`, `prefetch`, `write_behind`, `neg_cache`, read-through `SmallFileCache`, and exec-epoch invalidation).
- **Current `needy` sources to migrate**:
  - `crates/core-executor/src/fs/` (~6,730 LOC) — supersedes the initial `boxide-fs` scaffold in `boxide/boxide`
  - `crates/core-actor/src/fs/` (~5,680 LOC)

### 3. `boxide/boxide-run` (crate `boxide_run`, binary `runbox`) — Container & VM Boot Layer

Owns **only how to materialize a bootable environment and start/stop it across container and VM architectures**, returning raw transport channels (vsock / Unix socket / stdio). Zero knowledge of profiles, routing rules, pools, traces, reports, or chaos:

- **Multi-architecture boot drivers**: `linux-firecracker`, `linux-container` (`runc`/`runsc`/Docker), `macos-vz` (`vfkit`), `macos-apple-container`.
- **Boot media & layer preparation** *(kept together with boot drivers because container layers and VM kernel/rootfs/squashfs/ext4 preparation are tightly coupled to how each driver boots)*: `oci-registry`, `oci-layer`, `devcontainer-features`, and image/rootfs materialization.
- **Minimal guest boot stub (`init`)**: Mounts rootfs/channels and hands control over to the caller's transport endpoint.
- **Minimal contract**: `BootSpec -> start() -> RunningBox { channels, wait(), stop() }`.
- **Current `needy` sources to migrate**:
  - `crates/core-actor/src/driver/`, `crates/core-executor/src/driver/` (~6,500 LOC)
  - `crates/{oci-registry,oci-layer,devcontainer-features}` + image store/builder (~20,500 LOC)

### 4. `needy` — End-User Product & Policy Layer

Calls `boxide_run` to boot a box, `f3` to mount host filesystems, and `boxide` (RBEP v1) to run routed commands:

- **`needy-config`**: Profiles, recipes, merging, and validation.
- **`needy-core`**: Pure domain rules, command patterns, network allowlists, recipes, reports, and trait-based interception domains (`exec`, `net`, `file`) — chaos-free.
- **`needy-chaos`** *(landed in #178)*: Optional deterministic fault injection (`exec`, `net`, `file`, `sensor`) implementing `needy-core`'s interceptor traits.
- **`needy-trace`** *(batched SQLite landed in #176)*: High-throughput event pipeline.
- **`needy-daemon` & `needy-cli`**: Control plane (runs, scheduling, routing, pool, runners) and end-user CLI.

---

## 3. Protocol Unification (Removing Parallel Schemas)

1. **Drop duplicate `proto/rbep/v1/`** in `needy` and depend on `boxide-proto` directly (**-1,909 LOC**).
2. **Collapse `needy.v1.FsService` into `rbep.v1` FS**: carry `needy`-only mount metadata (`exclude`, `read_only`, `executor`, `target`) in `FsMount` extensions, eliminating dual FS clients and `crates/daemon/src/fs.rs` translation boilerplate (**-2.1k–3.5k LOC**).
3. **Retire legacy `sshfs` host-side mounts** once `linux-container` host-side mounts and `xtask/e2e` cells run exclusively on `boxide/f3` (**-1.1k+ LOC**).

---

## 4. End-User UX & Performance Priorities

1. **Landed (`#176`, `#177`, `#178`)**:
   - Batched SQLite trace writes + `PRAGMA synchronous=NORMAL` (45.2x local NVMe throughput).
   - WAN FUSE3 read-through small-file cache with `/run/needy/fs-epoch` invalidation on routed command exit (524x warm re-read speedup over WAN).
   - `start_hooks` run before user command routing activates (eliminates manual `to: actor` exceptions under `match: "**"`).
   - `needy-chaos` extracted from `needy-core`; 14 invariant counterexamples fixed with `proptest` suites.
2. **Next UX & onboarding improvements**:
   - **Non-blocking `profile check`**: Do not silently pull multi-hundred-MiB images during `needy config profile check --mode control`; report missing images and require explicit `--pull` / `needy image pull`.
   - **Simpler default profiles**: Provide concise built-in presets for remote-actor / local-client-executor workflows so users do not repeat `oci_runtime`, `runner: { client: true }`, and `match: "**"` boilerplate.
   - **Automatic orphan reconciliation**: Reap orphaned actor containers cleanly on daemon startup/recovery.
   - **Consistent CLI ergonomics**: Align `--profile` / positional flags across `profile check` and `run create`, and add `needy daemon status` as an alias for `needy daemon service status`.
