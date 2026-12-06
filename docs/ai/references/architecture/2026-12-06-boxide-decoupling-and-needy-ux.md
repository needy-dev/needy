# Boxide Decoupling & End-User Needy Roadmap

**Status**: Proposed architecture & active execution tracker (2026-12-06)
**Scope**: Decoupling low-level execution/filesystem/image/runtime plumbing from `needy` into `boxide` organization crates/sub-repositories, isolating chaos engineering (`needy-chaos`), and simplifying `needy` into a fast, end-user-facing product.

---

## 1. Design Goal: Thin Product (`needy`) over Fundamental Plumbing (`boxide`)

`needy` has grown to **~178k LOC** (~103.5k prod Rust, ~62.8k test Rust) because it currently owns both:

1. **End-user product surface**: profiles, command routing rules, workspace & context UX, reports, and optional chaos testing (`needy-chaos`).
2. **Low-level systems plumbing**: RBEP v1 wire protocol & flow-controlled sessions, FUSE3 client + `HostFs` server, PTY/process host + terminal/clipboard relay, OCI/devcontainer image building & layer registries, and container/microVM drivers.

Separating these layers lets **`boxide` org** own the reusable, multi-language (Rust + TypeScript/N-API) runtime primitives across multiple sub-repositories, while **`needy`** shrinks by **~45–55% (~45k–56k Rust LOC)** and focuses on zero-friction end-user setup and execution.

---

## 2. Target `boxide` Organization Topology

`boxide` is not limited to a single monorepo; each fundamental layer can live as a focused crate or sub-repository under `github.com/boxide`:

| Repository / Crate | Responsibility | Current `needy` Source | Est. LOC Moved |
|---|---|---|---:|
| **`boxide/boxide`** (`boxide-proto`, `boxide-rbep`, `boxide-js`) | Canonical `rbep.v1` Protobuf schema, framed byte-stream session/flow-control client & server, TypeScript SDK | `proto/rbep/v1/`, `crates/api-proto/src/gen/rbep/`, `crates/api-client/src/endpoint/` | ~4,370 |
| **`boxide/boxide-fs`** (`boxide-fs`, `boxide-fuse`) | Confinement, case-sensitivity, platform `HostFs` server (`linux`/`unix`/`windows`), and generic RBEP FUSE3 client (`fuse`, `hybrid_tmp`, `prefetch`, `write_behind`, `neg_cache`) | `crates/core-executor/src/fs/`, `crates/core-actor/src/fs/` | ~12,410 |
| **`boxide/boxide-exec`** (`boxide-process`, `boxide-relay`) | Cross-platform PTY/pipe process host (replay, detach, expiry) and terminal/clipboard relay | `crates/core-executor/src/process/`, `crates/core-executor/src/relay/` | ~5,220 |
| **`boxide/boxide-image`** (`oci-registry`, `oci-layer`, `devcontainer-features`, `boxide-image-store`) | OCI Distribution v2 client, tar/zstd/squashfs/ext4 layer builder, devcontainer features resolver, local image/layer store | `crates/{oci-registry,oci-layer,devcontainer-features}`, `crates/{core,core-actor,daemon}/src/image/` | ~20,500 |
| **`boxide/boxide-runtime`** *(future)* | Unified microVM (`firecracker`, `vz`) and container (`docker`/`runc`/`runsc`, `apple-container`) lifecycle drivers exposing RBEP channels | `crates/core-actor/src/driver/`, `crates/core-executor/src/driver/` | ~6,500 |

### What Stays in `needy`

- **`needy-config`**: Profiles, recipes, merging, and validation.
- **`needy-core`**: Pure domain rules, patterns, network allowlists, recipes, reports, and trait-based interception domains (`exec`, `net`, `file`) — **chaos-free**.
- **`needy-chaos`** *(extracted)*: Optional deterministic fault injection (`exec`, `net`, `file`, `sensor`) implementing `needy-core`'s interceptor traits.
- **`needy-trace`**: High-throughput event pipeline (WAL + `synchronous=NORMAL` + batched SQLite inserts).
- **`needy-daemon` & `needy-cli`**: Thin control plane (runs, scheduling, routing, pool, runners) and end-user CLI.

---

## 3. Protocol Unification (Removing Parallel Schemas)

1. **Drop duplicate `proto/rbep/v1/`** in `needy` and consume `boxide-proto` directly (**-1,909 LOC**).
2. **Collapse `needy.v1.FsService` into `rbep.v1` FS**: carry `needy`-only mount metadata (`exclude`, `read_only`, `executor`, `target`) in `FsMount` extensions, eliminating dual FS clients and `crates/daemon/src/fs.rs` translation boilerplate (**-2.1k–3.5k LOC**).
3. **Retire legacy `sshfs` host-side mounts** once `linux-container` host-side mounts and `xtask/e2e` cells run exclusively on `boxide-fuse` (**-1.1k+ LOC**).

---

## 4. End-User UX & Setup Simplifications

Observed friction points to eliminate as `needy` becomes more end-user-facing:

1. **Fast, non-blocking `profile check`**: `needy config profile check --mode control` must not silently pull multi-hundred-MiB container images during validation; report missing image status and require an explicit `--pull` or `needy image pull`.
2. **Zero-config local + remote onboarding**: Provide a single `needy init` / `needy up` flow that detects available local/remote drivers (`macos-vz`, `linux-container` `runc`/`runsc`, `linux-firecracker`), reconciles orphaned actor containers automatically on daemon startup/reap, and avoids requiring users to hand-author `oci_runtime` or `proxy_command` boilerplate.
3. **Consistent CLI flags**: Align `needy config profile check` (`--profile` vs positional) and `needy daemon status` (alias for `needy daemon service status`), and respect `actor.workspace: null` without silently auto-mounting cwd.
4. **Speed on the user-visible path**:
   - **Landed**: SQLite `PRAGMA synchronous=NORMAL` + batched `trace.db` multi-row transactions; parallel `copy_in` in guest init.
   - **Next**: Move `/run/needy/route` lookup into `images/stub/shim.c` (eliminates monolithic `needy` startup on every unrouted container command); persistent proxy in guest `init` with `SCM_RIGHTS` + warm muxed channel + fused `Decide+Exec` (1 RTT); daemon FS bypass when no file-chaos rules are active.
