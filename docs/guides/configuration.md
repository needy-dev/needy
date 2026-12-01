# Configuration Reference

A profile is YAML; unknown keys are errors, and `extends:` builds on another
profile (including `builtin:opencode`, `builtin:codex`, `builtin:pi`, and
`builtin:herdr`). See [`examples/`](../../examples) for complete profiles, and
run `needy config profile check PROFILE --mode control --cmd "bash -c pwd"` to
verify where a profile's actor, executors, and commands will run before
starting.

## Commands

Rules apply in order. A single-valued action takes its first assigned value.
Collections accumulate until `final: true` stops evaluation. A command with no
placement uses `default_executor`, or stays in the actor when none is set.

```yaml
commands:
  - { match: "{bash,sh,zsh} **", to: build }            # glob over the command line
  - { match: "git push **", deny: "no pushes from the agent" }
  - match: "pytest **"
    when: { cwd: "~/workspace/**", tty: false }
    to: build
    timeout: 10m
    env: { set: { CI: "1" } }
```

## Workspace

The directory the work operates on is one setting. The driving program starts in
it.

```yaml
actor:
  workspace:
    path: ~/project                      # in the actor
    from: executor:build:~/project       # live from an executor; or host:PATH (copied in), or omit it
    writable: true
```

`from: executor:NAME:PATH` mounts the executor's directory at `path` and maps
`path` to `PATH` for the commands routed there. `~` is the profile user's home
in the actor, the control host's home on `host:`, and the executor's own home on
an executor side.

Without `actor.workspace`, the workspace is the folder `needy run create` runs
in, when the executor that runs the commands
(`default_executor`, else the only one) can reach it: a native executor of the
creating client (`runner: { client: true }`), or a native or `linux-container`
executor on the control host when the CLI runs there too (it reaches the daemon
over a Unix socket). Any other executor fails the create and asks for
`workspace.from`. A profile without executors keeps the actor's home.
`run create` prints where the workspace is.

For a reachable native executor with POSIX source paths, an implicit workspace keeps its source path
inside the actor. When no `host_fs` was written, needy also projects the source
filesystem and inherits its home (`home: inherit`, `exclude_preset: minimal`).
This makes sibling projects and user configuration available without registering
each project. Writes use the source account's permissions; leaving the workspace
does not make a projected path read-only. A `linux-container` executor still
binds its workspace at `~/workspace`.

Windows drive paths retain the existing `~/workspace` namespace; automatic
drive-path identity projection is deferred until its Linux actor namespace is
defined. This change does not claim Windows client runtime verification.

Written workspaces, `host_fs` settings, home file mappings, and home path maps
keep their explicit meaning. Profiles without executors still use a private
actor home. These defaults are implemented by the
[workspace policy](../../crates/daemon/src/workspace.rs); behavioral coverage is
in its [daemon tests](../../crates/daemon/src/workspace_test.rs). This is automated
control-plane evidence, not a live actor support claim.

### Source filesystem and user configuration

`host_fs` projects executor directories at their original paths. For example:

```yaml
executors:
  local: { driver: native }
host_fs:
  from: local
  home: inherit
  exclude_preset: minimal
  read_only: ["~/reference"]
  exclude: ["~/private"]
```

The workspace determines the starting directory; the filesystem projection
determines which other paths are visible. `writable` defaults to true, and
`read_only` and `exclude` can restrict individual subtrees. `roots` can select
the projected roots explicitly. Linux actor system directories remain its own.

`home: inherit` also presents the source account's home at the actor user's
home, so programs can find configuration through `$HOME`. Its home path map
routes references to those same source files. Explicit file mounts and sync
copies overlay their own targets. A written `host_fs` defaults to `home: actor`,
which keeps the previous private actor home; `cwd: workspace` keeps the
workspace's configured actor path instead of choosing its identity path.

Exclusion presets are `default` (credentials, caches and tool state), `minimal`
(OS keychains), and `none` (only explicit exclusions). The implicit local
projection uses `minimal`; it does not automatically classify ordinary home
files as read-only. Control-host FUSE mount points are hidden from that view to
prevent recursive traversal into the mount itself.

For an unrestricted inherited home backed by a native executor on the control
host, Feature sync mappings under that home use the original account directory
as their store, creating it if missing. Each run still receives its own copy
and merges it back at the end, with the Feature's filters and conflict rules.
Explicit profile file mappings take precedence. Client/remote runner sources
and projections with exclusions or read-only rules retain the existing managed
Feature store; automatic inheritance of those state sources is deferred until
executor-backed, policy-aware sync is available. The report names the store
actually used. See the [sync regression test](../../crates/daemon/src/sync_test.rs)
for source-state seeding, merge-back and preservation of native session changes.

Existing managed stores are retained when the new local defaults select an
account directory. They are not automatically merged into it: historical state
may identify projects by the old actor workspace path. Select the old store
through an explicit `files` mapping to continue using it; migration between
those origins is a separate decision.

## Files

Named mappings move other files between the control host (`host:`), the actor
(`actor:`), and an executor (`executor:NAME:`). `run_files` lists the ones every
run uses; a rule's `files:` adds some for the commands it matches.

```yaml
files:
  login-in:                        # copied in when the run starts
    mode: copy-in
    from: "host:~/needy-state/opencode/"
    to: "actor:~/.local/share/opencode/"
    filter: ["- /cache/**", "+ **"]
  login-out:                       # copied back when the run ends (not on `run stop --now`)
    mode: mirror-out
    from: "actor:~/.local/share/opencode/"
    to: "host:~/needy-state/opencode/"
run_files: [login-in, login-out]
```

A `mode: sync` mapping (`from: "host:STORE"`, `to: "actor:PATH"`) shares state
across concurrent runs and survives `run stop --now`: each run works on its own
copy of the store and merges back three-way when it ends, with an `on-conflict`
map (`store`, `run`, `lines`) and pluggable merge drivers (such as OpenCode's
SQLite row-merge driver). Dev Container features can declare sync mappings under
`customizations.needy.files` so agent profiles sync state automatically. See
[Sync mapping](../TERMS_AND_CONCEPTS.md#sync-mapping).

`mode: mount` accepts an executor directory **or one existing regular file**.
For example, to keep a driving program's settings on the creating client:

```yaml
executors:
  local:
    driver: native
    runner: { client: true }
files:
  settings:
    mode: mount
    from: "executor:local:~/.config/needy/claude/settings.json"
    to: "actor:~/.claude/settings.json"
    writable: false                # default; true writes back to this source
run_files: [settings]
```

This mounts only `settings.json`; other files in the actor's `.claude` directory
remain visible, and the executor's sibling files are not exposed. A missing
target is created as a file; an existing target file is covered without
truncating its underlying contents. A directory or symlink at a file target is
an error. The source must exist before the run starts. The source is read on
each new open, including after an executor-side atomic replacement; already
open handles keep their original file. Actor-side writes can update/truncate
the mounted file, but cannot unlink or atomically rename over the mount point
(mount the directory instead if the program saves that way).
Single-file mounts use direct I/O; mount the parent directory for programs
that require memory-mapped file access.

Parent directories mount before child files, including Feature sync mounts.
When a file target is absent in a sync store, exclude its relative path in
that sync mapping's `filter` (for example `- /settings.json`) so the empty
mount-point placeholder is not merged into the store.

Single-file mounts require the native FUSE3 backend on the actor and
`FsService` single-file support on the executor; upgrade the guest and the
executor/runner together. Legacy `NEEDY_FS_BACKEND=sshfs` remains directory-only.
The YAML schema and `needy run create --profile PROFILE.yaml` command do not
change. Behavioral coverage: [filesystem service tests](../../crates/core-executor/src/fs/mod_test.rs)
and the [`file-mount` e2e scenario](../../xtask/src/e2e/scenarios.rs).

## Network

The actor has no network of its own: everything goes through the gateway on the
control host. HTTPS is tunnelled as is (no MITM, no injected CA, and so no
injected headers).

```yaml
actor:
  network:
    allow: [opencode.ai, "*.opencode.ai"]   # `*.x` also matches `x`
    services:
      ollama:                               # in the actor: http://ollama.needy
        url: http://127.0.0.1:11434         # resolved on the control host
```

A service is a plain-HTTP name the actor uses; the gateway forwards it to `url`,
so the actor never learns the real address. `needy config profile check` lists
the services and warns when a URL does not answer from the control host. The
gateway blocks loopback/link-local SSRF targets by default, accepts additional
`--gateway-block-cidr` rules. A remote actor's runner runs its gateway itself
with the same policy, so its service URLs are resolved from the runner's host;
for older runners the daemon serves the gateway over an authenticated TCP
listener (`--gateway-listen`). Since v0.0.19,
`--gateway-upstream socks5h://HOST[:PORT]` on `needy runner
serve` or `needy daemon serve` sends the actor's allowed traffic (not its
services) through a SOCKS5 proxy, with `--gateway-upstream-credentials-file`;
traced requests then carry `via`. See
[multi-machine](multi-machine.md#automated-and-multi-tenant-deployments).

## Chaos

Named faults, each in one domain, with real effects. They fire from a seed, so a
replayed run injects the same ones; a fault without `probability`, `nth`,
`times`, `after`, or `until` fires on every match.

```yaml
chaos:
  seed: 1
  faults:
    curl-down:
      exec: "curl **"                   # the command exits 7 without running
      exit: 7                           # or signal: SIGSEGV, hang: true, delay: 2s
      stderr: "curl: (7) Failed to connect\n"
      times: 3
    flaky-json:
      file: { open: "**/*.json" }
      errno: EIO                        # ENOENT, EACCES, EPERM, EOPNOTSUPP or EIO
      probability: 0.1
    slow-example:
      net: { connect: "*.example.com" }
      delay: 2s                         # or refuse, reset, hang; status: 503 with net: { request: ... }
    overheat:
      sensor: { temp_c: 101 }
      at: 30s
```

Change a live run's faults; the trace records each change:

```sh
needy run chaos add api-down --request ollama.needy --status 503 --after 1m
needy run chaos ls
needy run chaos rm api-down
```

## Executors

```yaml
executors:
  build:
    driver: linux-container        # or native
    runner: { labels: [kvm] }      # where; the control host when absent
    key: "{run}"                   # commands with the same key share an instance
    max_procs: 8
    container:                     # typed engine options
      image: needy-executor:latest
      cpus: 2
      memory: 4GiB
      env: { LANG: C.UTF-8 }
  mac: { runner: mac, path_map: { ~/tools: ~/needy-tools } }   # values: the runner's home
```

Privileged options (`privileged`, `cap_add`, `devices`, `gpus`, host mounts
outside the workspace) need the operator. Containers needy creates carry the
labels `needy.run` and `needy.role` (`actor` or `executor`):
`docker ps --filter label=needy.run=RUN` lists a run's containers.

## Actor images, recipes, and `builtin:`

```yaml
actor:
  driver: linux-firecracker
  recipe: builtin:gce-ubuntu-22.04   # or a path to your own recipe
  seed: worker-1                     # optional: stable SMBIOS, MAC, and /etc/machine-id
  image:
    root: ubuntu:24.04               # optional; defaults to ubuntu:24.04
    pull_policy: if-not-present      # if-not-present (default), always, or never
    layers:
      - feature: ghcr.io/needy-dev/features/opencode:1  # OCI, https, local path, or builtin:sshfs
      - run: apt-get update && apt-get install -y jq
    env: { OPENCODE_DISABLE_AUTOUPDATE: "1" }
    hooks:
      start: ["echo ready"]
      stop: ["echo bye"]
  command: [opencode]
user: { name: bob, uid: 1001, gid: 1001 }   # whoami, id, HOME and getent agree in the actor
```

- **Image definitions** (inline under `actor.image` or in a separate `.yaml`
  file) layer Dev Container `feature:` entries and `run:` commands over a
  `root:` OCI image, with optional `pull_policy:`, `env:`, and `hooks:` (`start`
  / `stop`). Layers build and cache automatically on `needy run create` or
  `needy image build` (no repo checkout needed), and a sibling `.lock` file pins
  OCI feature digests and interactive commits from `needy image edit`:
  ```sh
  needy image edit --profile builtin:opencode
  needy image log --profile builtin:opencode
  needy image rollback --profile builtin:opencode
  needy image export --profile builtin:opencode -o opencode.tar
  needy image prune
  ```
- **Sharing built layers**: `needy daemon serve --layer-registry REPOSITORY`
  (or `needy config set daemon.layer_registry REPOSITORY`) shares built steps
  through an OCI registry repository such as
  `registry.example.com/needy/layers`. A step this daemon has not built is
  pulled from the registry before it is built, and a built step is pushed
  there as an ordinary OCI image tagged `key-<cache key>`: one gzip layer, a
  standard image config, and needy's metadata in `dev.needy.image.*`
  manifest annotations, so `crane`, `skopeo` or any registry can copy and keep
  it. An `http://` prefix opts into a plain-HTTP registry, which never gets
  credentials. A failed lookup, pull or push is logged and traced
  (`image.layer.pull`, `image.layer.push`) without failing the build.
- **Registry credentials and TLS** (feature fetches, the layer registry and
  `actor.image` imports):
  - Credentials come from the Docker credential store: `$DOCKER_CONFIG/config.json`
    (default `~/.docker/config.json`), its `auths`, `credHelpers` and
    `credsStore`, so `docker login` and helpers such as
    `docker-credential-ecr-login` work. An `identitytoken` (ACR, Docker Hub
    SSO) is exchanged at the registry's token service for an access token;
    it is never sent to the registry itself. Each process (control daemon,
    runner) reads its own store; credentials are never forwarded.
  - TLS trusts the system's store (and `SSL_CERT_FILE` / `SSL_CERT_DIR`) and
    the CA files of the registry's host in containers-style `certs.d`:
    `$XDG_CONFIG_HOME/containers/certs.d/HOST[:PORT]/*.crt` (default
    `~/.config/containers/certs.d`), then `/etc/containers/certs.d`, then
    `/etc/docker/certs.d`. A host with a port may also be spelled
    `HOST_PORT_` (containerd's spelling, tried first) and is `HOSTPORT` on
    Windows. The first directory that exists for the host is
    used. Client certificates (`*.cert`, `*.key`) are not presented yet.
  - `needy daemon serve --insecure-registry HOST[:PORT]` (repeatable; or
    `daemon.insecure_registries: [HOST]` in the settings file) stops verifying
    that host's TLS certificate, and logs a warning on every connection. It
    does not switch to plain HTTP and still sends credentials; prefer putting
    the registry's CA in `certs.d`.
- **Prebuilt OCI references**: `actor.image: REF` names an image built `FROM`
  `ghcr.io/needy-dev/needy/actor-base`. The container drivers run it as it is;
  the VM drivers import its layers above `actor-base` from its registry and
  attach them to the base VM image (`needy image build --from REF` imports
  ahead of a run). See [Agent images](agent-images.md) and
  [`examples/custom-image`](../../examples/custom-image/Dockerfile).
- **Recipes & stable identity**: recipes set CPU model and count, memory,
  kernel, firmware strings, devices, hostname (`instance-{time}`),
  `os.machine_id` (`/etc/machine-id`), and `required:` identity fields. Setting
  `actor.seed` derives per-machine values deterministically across runs instead
  of from each run ID. `needy image build --recipe RECIPE` builds a kernel with
  a recipe's kernel options (needs a repo checkout).
- **What is `builtin:`**: needy keeps its embedded catalog small — two recipes
  (`builtin:gce-ubuntu-22.04`, `builtin:dell-optiplex-ubuntu-24.04`), one
  feature (`builtin:sshfs`, auto-prepended for custom roots), and four minimal
  agent profiles (`builtin:opencode`, `builtin:codex`, `builtin:pi`,
  `builtin:herdr`) that pull their features from `ghcr.io/needy-dev/features/*`.

## Environment and data

### Actor environment files

`needy run create` reads `.env` from the creating client's current directory
and passes its entries to the actor's driving program. It does not search
parent directories or the profile directory. A missing default `.env` is
ignored; an unreadable or malformed file fails before connecting to control.

Use `--env-file PATH` to select a file instead of the default `.env`. Relative
paths use the client's current directory. Repeat the flag to merge files in
order; later entries win, including repeated entries within one file.

```sh
# Read .env in the client's current directory, if present.
needy run create -f profile.yaml

# Read only the selected files; explicit -e entries take precedence.
needy run create -f profile.yaml \
  --env-file common.env --env-file project.env -e MODE=trial
```

For the same key, precedence is `-e KEY=VALUE` > environment files >
`actor.env` in the profile > image defaults. An explicitly selected file must
exist. To bypass the default `.env`, select an empty file with `--env-file`.

Files use `dotenvy` syntax: `KEY=VALUE`, comments, empty values, quoted values
and multiline quoted values. In unquoted and double-quoted values, `$NAME`
and `${NAME}` use the client's environment first, then earlier entries in the
same file; single quotes preserve literal text. Shell commands are not run.
YAML values are not interpolated, and `-e` still requires `KEY=VALUE`.

File entries are merged into the submitted actor configuration without
changing the CLI's own process environment, connection selection, or source
profile. They use the same configuration transport and storage as `actor.env`;
this does not add a separate secret store or a live environment update.
Parse errors do not print file contents or variable values.

Evidence level: automated [CLI integration tests](../../crates/cli/tests/cli/env_files.rs)
cover submitted configuration, precedence, client paths and failure handling
with a stand-in actor; they do not boot a real Codex actor.

### Needy process environment

| Variable | Meaning |
| --- | --- |
| `NEEDY_STATE_DIR` | traces, `state.db`, run directories, the socket on macOS (`$XDG_STATE_HOME/needy`) |
| `NEEDY_DATA_DIR` | VM images in `images/<driver>/`, layer store, locks, and guest disks (`$XDG_DATA_HOME/needy`) |
| `NEEDY_CONFIG_DIR` | the global configuration, saved connections, and `profiles/` (`$XDG_CONFIG_HOME/needy`) |
| `NEEDY_RUNTIME_DIR` | the daemon's socket, and a `linux-container` actor's workspace mount points in `mounts/<run>/` (`$XDG_RUNTIME_DIR/needy`, else the state directory) |
| `NEEDY_REPO` | the checkout `needy image build` builds base images from, when not run inside it |
| `DOCKER_HOST` | the Docker-compatible engine (Docker Engine, OrbStack, Podman) |

`--config FILE` selects the client configuration file, `--context NAME` selects
a saved connection for one invocation, and `-v` turns on logs.
