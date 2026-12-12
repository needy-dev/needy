# Terminal image paste and clipboard bridge for interactive actors

**Status**: implemented (Slices 1–2, unit and in-process daemon relay verified;
live Ghostty + Claude Code actor probe pending), 2026-12-01.
Slice 3 (audit trace events) remains an optional follow-up.

**Staging path update (2026-12-11):** current guests keep internal attachments
under `/run/needy/attachments`, outside hybrid `/tmp`. The original paths below
describe the initial design; clients use the path returned by `StageFileResponse`.
See [the session deadlock fix and regression evidence](2026-12-11-actor-session-native-staging.md).

Related notes:

- [Terminals, attach and the interactive actor](2026-11-10-terminal-attach-design.md)
- [TUI fidelity: evidence](2026-11-13-tui-fidelity-evidence.md)

## Problem

When a driving program such as **Claude Code** runs inside an isolated Linux
actor (microVM or container) and a user attaches from a local terminal such as
**Ghostty** (`needy run create -it` or `needy run attach`), two routine
image-input workflows fail:

1. **Pasting a screenshot from the clipboard (`Ctrl+V`).**
   Terminals only transmit text over bracketed paste; pressing `Ctrl+V` sends
   a keystroke (`0x16` or Kitty keyboard `CSI 118 ; 5 u`), and the TUI itself
   reads the OS clipboard from inside the machine where it runs. On Linux,
   Claude Code invokes `wl-paste` or `xclip` to read `image/png`. Inside an
   actor there is no display server and no access to the connecting client's
   clipboard, so the paste fails ("No image found in clipboard").
2. **Dragging and dropping a local image into Ghostty.**
   Ghostty sends the client host's local file path inside a bracketed paste
   (for example `\x1b[200~/Users/.../Screenshot\ 1.png\x1b[201~`). That path
   does not exist inside the actor's filesystem (locally in a VM/container or
   on a remote runner), so Claude Code leaves it as plain text instead of
   attaching an image.

### Non-goals for this slice

- Detached-start terminal capability negotiation (G15 in
  [2026-11-10-terminal-attach-design.md](2026-11-10-terminal-attach-design.md))
  and `TERM_PROGRAM` forwarding.
- Retaining Kitty Graphics Protocol, Sixel, iTerm2 inline images (OSC 1337), or
  OSC 8 hyperlinks across `vt100` redraws.
- Actor-initiated reads of arbitrary client filesystem paths.
- Changes to OSC 52 clipboard writes (live bytes already pass through `relay`).
- Clipboard bridging for non-actor `needy exec -t` processes (the wire format
  leaves room for it, but slice 1 targets actor terminals in `TerminalService`
  only).

## Architecture Overview

Both workflows ride the existing bidirectional `ProcessService::Exec` stream
between the attaching CLI and the actor's guest `TerminalService`.

Because remote actor runs tunnel raw `ExecRequest` and `ExecResponse` messages
through `BridgeLink` (`crates/daemon/src/bridge.rs`, `bridge_terminal_task`),
reusing `ProcessService::Exec` works uniformly across:

- local VM actors (`macos-vz`, `linux-firecracker`),
- local container actors (`linux-container`, `macos-apple-container`), and
- remote actors attached through a runner bridge.

### Flow 1: `Ctrl+V` clipboard image paste (controlled clipboard bridge)

```mermaid
sequenceDiagram
  participant G as Ghostty
  participant R as needy CLI (relay)
  participant D as Control Daemon / Bridge
  participant T as Guest TerminalService
  participant C as Claude Code (PTY)
  participant S as Guest wl-paste / xclip shim

  G->>R: Ctrl+V (0x16 or CSI 118;5u)
  Note over R: Record last_paste_gesture = now()
  R->>D: ExecRequest::Stdin(Ctrl+V)
  D->>T: ExecRequest::Stdin(Ctrl+V)
  T->>C: PTY write (Ctrl+V)
  C->>S: exec wl-paste / xclip (TARGETS / image/png)
  S->>T: local IPC (/run/needy/clipboard.sock)
  T->>D: ExecResponse::ClipboardRequest(id, mime_types)
  D->>R: ExecResponse::ClipboardRequest(id, mime_types)
  Note over R: Check policy (images-only + within 3s gesture window)
  R->>R: Read client OS clipboard (NSPasteboard / Linux tool)
  R->>D: ExecRequest::ClipboardResponse(id, OK, image/png, bytes)
  D->>T: ExecRequest::ClipboardResponse(id, OK, image/png, bytes)
  T->>S: IPC reply (bytes)
  S->>C: stdout (PNG bytes), exit 0
  Note over C: Attaches [Image #1]
```

### Flow 2: Drag-and-drop image into Ghostty (client-initiated file staging)

```mermaid
sequenceDiagram
  participant G as Ghostty
  participant R as needy CLI (relay)
  participant D as Control Daemon / Bridge
  participant T as Guest TerminalService
  participant C as Claude Code (PTY)

  G->>R: Bracketed paste: CSI 200~ /local/path/shot.png CSI 201~
  Note over R: Buffer <= 4 KiB, no newline; parse path(s) via shell-words
  Note over R: Verify regular local file, image type, size <= 20 MiB
  R->>D: ExecRequest::StageFile(id, filename, mime, bytes)
  D->>T: ExecRequest::StageFile(id, filename, mime, bytes)
  Note over T: Atomic write to /tmp/needy-paste/<id>-shot.png (0600, run user)
  T->>D: ExecResponse::StageFileResponse(id, /tmp/needy-paste/<id>-shot.png)
  D->>R: ExecResponse::StageFileResponse(id, /tmp/needy-paste/<id>-shot.png)
  R->>D: ExecRequest::Stdin(CSI 200~ /tmp/needy-paste/<id>-shot.png CSI 201~)
  D->>T: ExecRequest::Stdin(...)
  T->>C: PTY write (guest path)
  Note over C: Reads /tmp/needy-paste/<id>-shot.png, attaches [Image #1]
```

## Wire Contract (`proto/needy/v1/process.proto`)

All additions below are **provisional** and additive to the existing
`ProcessService::Exec` bidirectional stream:

```protobuf
message ExecAttach {
  string process_id = 1;
  bool replay = 2;
  WindowSize window = 3;
  bool read_only = 4;
  string run_id = 5;
  // Provisional: whether this writable client can answer ClipboardRequest messages.
  bool clipboard = 6;
}

message ExecStarted {
  // ... existing fields 1..6 ...
  // Provisional: whether the server/guest accepts StageFileRequest messages.
  bool supports_stage_file = 7;
}

message ExecRequest {
  oneof payload {
    // ... existing fields 1..8 ...
    ClipboardResponse clipboard_response = 9;
    StageFileRequest stage_file = 10;
  }
}

message ExecResponse {
  ErrorDiagnostic diagnostic = 9;
  oneof payload {
    // ... existing fields 1..8 ...
    ClipboardRequest clipboard_request = 10;
    StageFileResponse stage_file_response = 11;
  }
}

message ClipboardRequest {
  uint64 id = 1;
  // Requested MIME types in preference order (e.g. "image/png").
  // Empty asks for the list of available MIME types (`--list-types` / `TARGETS`).
  repeated string mime_types = 2;
  // Maximum payload size in bytes accepted by the guest.
  uint32 max_bytes = 3;
}

enum ClipboardStatus {
  CLIPBOARD_STATUS_UNSPECIFIED = 0;
  CLIPBOARD_STATUS_OK = 1;
  CLIPBOARD_STATUS_EMPTY = 2;
  CLIPBOARD_STATUS_UNSUPPORTED_TYPE = 3;
  CLIPBOARD_STATUS_DENIED = 4;
  CLIPBOARD_STATUS_TOO_LARGE = 5;
  CLIPBOARD_STATUS_ERROR = 6;
}

message ClipboardResponse {
  uint64 id = 1;
  ClipboardStatus status = 2;
  repeated string available_mime_types = 3;
  string mime_type = 4;
  bytes data = 5;
  string error = 6;
}

message StageFileRequest {
  uint64 id = 1;
  // Basename hint; receiver strips any directory components and sanitizes.
  string filename = 2;
  string mime_type = 3;
  bytes data = 4;
}

message StageFileResponse {
  uint64 id = 1;
  // Absolute path created inside the actor.
  string path = 2;
  // Non-empty when staging was refused or failed.
  string error = 3;
}
```

### Size limits and compatibility

- **Payload cap**: `MAX_ATTACHMENT_BYTES = 20 * 1024 * 1024` (20 MiB) on both
  `ClipboardResponse.data` and `StageFileRequest.data`. Retina PNG screenshots
  frequently exceed tonic's default 4 MiB gRPC frame limit (typically 5–15 MiB)
  before the TUI downscales them.
- **gRPC message limits**: `crates/api-server/src/server.rs` already configures
  `max_decoding_message_size(usize::MAX)` on `ProcessServiceServer`, but the
  guest `TerminalService` in `crates/core-actor/src/guest/init/program.rs`, the
  `api-client` gRPC clients, and the runner bridge's `TerminalTask` stream must
  be audited and raised to at least `24 MiB` (payload cap + protobuf overhead).
- **Version skew**:
  - Older clients already ignore unknown `ExecResponse` payloads
    (`crates/api-client/src/exec.rs`), and advertise `clipboard = false`, so a
    newer guest fails clipboard requests immediately without blocking.
  - A newer client checks `ExecStarted.supports_stage_file` before attempting
    `StageFileRequest`; against an older guest or an executor `needy exec -t`,
    dragged paths pass through unchanged without a timeout penalty.

## Component Design

### 1. Client Relay (`crates/core-executor/src/relay/` and `crates/cli`)

#### CLI surface (provisional)

On `needy run create -it` and `needy run attach`:

- `--clipboard <images|all|off>` (provisional; default `images` when
  interactive TTY and not `--read-only`, otherwise `off`):
  - `images`: answers `ClipboardRequest` for `image/*` MIME types only, and
    only inside the user-gesture window.
  - `all`: also allows `text/*` MIME types (still gesture-gated by default).
  - `off`: advertises `ExecAttach.clipboard = false` and rejects any request.
- `--no-paste-files` (provisional; default enabled when interactive TTY and not
  `--read-only`, disabled otherwise): disables drag-and-drop local image
  staging.

#### Gesture tracking for `Ctrl+V`

The stdin pipeline (`crates/core-executor/src/relay/mod.rs` / `keys.rs`) already
knows how terminals encode control keys across raw mode, Kitty keyboard
protocol, and xterm `modifyOtherKeys`. When the relay forwards any encoding of
`Ctrl+V`:

- `0x16`,
- `\x1b[118;5u` or `\x1b[118;5:1u` (Kitty keyboard),
- `\x1b[27;5;118~` (`modifyOtherKeys`),

it records `last_paste_gesture = Some(Instant::now())`.

When `Event::ClipboardRequest` arrives on `ExecStream`:

1. Read-only or `clipboard == off` → reply `CLIPBOARD_STATUS_DENIED`.
2. If `last_paste_gesture` is missing or older than **3 seconds** → reply
   `CLIPBOARD_STATUS_DENIED` (with debug log). Note: a single `Ctrl+V` typically
   triggers two back-to-back calls (`list_types` then `read`), so the 3-second
   window is not consumed on the first call.
3. Read the local clipboard on a blocking task (`spawn_blocking`) so the relay
   event loop never stalls terminal output.
4. Filter MIME types according to policy (`images` restricts both
   `available_mime_types` and `data` to `image/*`).
5. Enforce `min(req.max_bytes, MAX_ATTACHMENT_BYTES)`; if exceeded, reply
   `CLIPBOARD_STATUS_TOO_LARGE`.

#### Drag-and-drop bracketed paste staging

In the stdin forwarder (`relay/mod.rs`), add a small bracketed-paste scanner
alongside `DetachKeys`:

- On seeing `PASTE_START` (`\x1b[200~`), begin buffering pasted bytes **only if**
  `paste_files` is enabled and `ExecStarted.supports_stage_file` is true.
- **Fast-path flush**: if the buffered paste exceeds `4 KiB`, or contains `\n`
  or `\r`, immediately forward `PASTE_START` + buffered bytes and switch to
  pass-through until `PASTE_END` (`\x1b[201~`). Normal multi-line text or code
  pastes incur zero buffering delay.
- When `PASTE_END` arrives within `4 KiB` and without newlines:
  1. Parse the UTF-8 content with `shell_words::split` (already a workspace
     dependency). Ghostty shell-escapes spaces in dragged paths
     (`/Users/.../Screen\ Shot.png`), and other terminals quote them
     (`'/Users/.../Screen Shot.png'`); `shell_words` handles both.
  2. Require non-empty tokens where **every** token:
     - resolves to an existing regular file (`std::fs::metadata(path)` with
       `is_file()`, rejecting directories, FIFOs, sockets, device nodes),
     - has a recognized image extension (`.png`, `.jpg`, `.jpeg`, `.gif`,
       `.webp`, `.bmp`, `.tiff`, `.tif`, `.heic`, case-insensitive) and matching
       image magic bytes, and
     - has size `<= MAX_ATTACHMENT_BYTES`.
  3. If any check does not match (normal text, URL, non-image file, or a path
     that does not exist locally), forward the original paste bytes unchanged.
  4. For each matched file, send `ExecRequest::StageFile` and await the matching
     `ExecResponse::StageFileResponse` (with a bounded timeout, e.g. `10s`,
     while continuing to drain stdout so the terminal stays responsive).
  5. If all files stage successfully, join the returned actor paths with spaces
     (shell-escaped if needed) inside `PASTE_START` … `PASTE_END` and forward as
     `ExecRequest::Stdin`.
  6. If any stage fails or times out, fall back to forwarding the original raw
     paste bytes and log a debug/warning diagnostic.

#### Client OS clipboard backend

Keep the clipboard reader behind a small trait at the OS boundary:

- **macOS** (primary Ghostty target): read `NSPasteboard.generalPasteboard`
  directly (accepting `public.png` directly, or converting `public.tiff` /
  `NSBitmapImageRep` to PNG). Avoids shelling out to `osascript` (slow,
  ~100 ms, and temp-file based).
- **Linux client**: shell out to `wl-paste` (when `WAYLAND_DISPLAY` is set) or
  `xclip` (when `DISPLAY` is set). Keeps the Linux binary free of X11/Wayland C
  dependencies so static musl builds stay intact.
- **Windows client**: deferred (`TODO(clipboard-windows)` — return
  `CLIPBOARD_STATUS_UNSUPPORTED_TYPE` until Windows terminal support lands).

### 2. Control Plane & Bridge (`crates/api-server`, `crates/daemon`)

- `crates/api-server/src/control.rs`: add `clipboard: bool` to `ExecOpen::Attach`,
  `supports_stage_file: bool` to `Started`, `ClipboardResponse` and `StageFile`
  to `ExecInput`, and `ClipboardRequest` and `StageFileResponse` to `ExecOutput`.
- `crates/api-server/src/protocol/domain.rs`: 1:1 proto ↔ domain conversions.
- `crates/daemon/src/relay/mod.rs`:
  - Forward `ClipboardResponse` and `StageFile` upstream (dropping both if the
    caller attached `read_only`, matching the existing guard for `Stdin`/`Resize`).
  - Forward `ClipboardRequest` and `StageFileResponse` downstream to the client.
  - Stream filters (`filter.rs`, file interception domain) apply only to
    `Stdin`/`Stdout` and pass these structured messages through untouched.
- `crates/daemon/src/bridge.rs` and `crates/daemon/src/actor_runner.rs`:
  already forward raw `ExecRequest` and `ExecResponse` over `TerminalTask`
  without inspecting payload variants. Verify message size limits on the bridge
  client/server.

### 3. Guest Actor (`crates/core-actor/src/guest/` and `crates/cli/src/main.rs`)

#### `TerminalService` (`crates/core-actor/src/guest/init/program.rs`)

`TerminalService` already wraps `ExecutorService` for the actor's driving
program. Extend it with two small coordinators owned by `run_on_terminal`:

1. **`ClipboardHub` (seat-aware clipboard router)**:
   - Tracks attached writable clients that sent `ExecAttach.clipboard == true`,
     along with a `last_active` counter incremented on `ExecAttach` and every
     `ExecRequest::Stdin` (mirroring `Seats` in `process/proc.rs`).
   - Holds a per-client sideband `mpsc::Sender<ExecResponse>` merged into that
     client's outbound `ExecStream`, so `ClipboardRequest` and
     `StageFileResponse` go **only** to the target client and never through
     `Proc`'s fan-out or `vt100` screen model.
   - Serves `/run/needy/clipboard.sock` (Unix socket owned by `user.uid:user.gid`,
     mode `0600`).
   - When a guest shim connects and sends a local request:
     - Select the most recently active writable client with `clipboard == true`.
     - If none exists, immediately reply `EMPTY` (no wait).
     - Assign a monotonic `id`, register a `oneshot::Sender<ClipboardResponse>`,
       send `ClipboardRequest` on that client's stream, and await the reply
       with a `3s` timeout (also aborting immediately if that client
       disconnects).
2. **`AttachmentStore` (staged files in `/tmp/needy-paste/`)**:
   - Created by `init` at `/tmp/needy-paste/` with mode `0700` owned by
     `user.uid:user.gid` (outside the workspace, so mirror-out and `git status`
     never see staged attachments, and VM/container teardown cleans them up).
   - On `ExecRequest::StageFile` from a writable client:
     - Validate `data.len() <= MAX_ATTACHMENT_BYTES`.
     - Sanitize `filename`: take basename only, keep `[A-Za-z0-9._-]`, fallback
       to `paste.png`, prefix with `<seq>-` to prevent collisions.
     - Enforce total budget `100 MiB` per run by evicting oldest staged files
       before writing.
     - Atomic write: write to `.tmp-<seq>`, `chown(uid, gid)`, `chmod(0600)`,
       `rename` to final path.
     - Reply `StageFileResponse { id, path, error: "" }` on that client's
       stream.

#### Guest `wl-paste` and `xclip` shims

- **Zero base-ABI change**: create symlinks in a dedicated directory
  `/run/needy/tools/` (provisional, separate from `STUB_DIR = "/run/needy/bin"`
  so `proxy.rs` never treats them as `Local::Missing`):
  - `/run/needy/tools/wl-paste -> /.needy/needy`
  - `/run/needy/tools/xclip -> /.needy/needy`
- **Dispatch in `crates/cli/src/main.rs` (`guest()`)**:
  - On Linux, when `/proc/self/exe` resolves to `/.needy/needy` and `argv[0]`
    basename is `wl-paste` or `xclip`, invoke
    `needy_core_actor::guest::clipboard_main(...)` directly — no `/bin/sh` fork,
    no base-image rebuild.
- **Supported flags**:
  - `wl-paste`:
    - `--list-types` / `-l` → sends `ClipboardRequest { mime_types: [] }`,
      prints one MIME type per line.
    - `--type <mime>` / `-t <mime>` (optional `--no-newline` / `-n`,
      `--primary` / `-p`) → requests `<mime>`, writes raw bytes to stdout.
    - No `--type` → requests `["text/plain;charset=utf-8", "text/plain"]`.
    - Non-OK status → prints concise reason to stderr and exits `1`.
  - `xclip`:
    - Recognizes `-selection`/`-sel` (`clipboard`/`clip`), `-o`/`-out`,
      `-t`/`-target <mime>`.
    - `-t TARGETS` → sends `ClipboardRequest { mime_types: [] }`, prints
      `TARGETS` plus returned MIME types (mapping `text/plain;charset=utf-8` to
      `UTF8_STRING` as well when text is allowed).
    - `-t <mime>` → requests `<mime>`, writes raw bytes to stdout.
    - Write invocations (`-i` / `-in` without `-o`) → exit `1` cleanly with a
      clear message (clipboard write stays on OSC 52).
- **`PATH` and routing interaction**:
  - Add `/run/needy/tools` to the driving program's `PATH` ahead of
    `image_path` (but after container `TRAMPOLINE_DIR` so explicit route rules
    still win). Placing it ahead of `image_path` ensures the bridge works even
    if a base/agent image already ships `/usr/bin/xclip` or `/usr/bin/wl-paste`
    (which would fail with "Can't open display" inside an actor).
  - Under `route: *` in a VM actor (`binfmt_needy`), `proxy.rs` treats
    `/run/needy/tools/wl-paste` as `Local::Program(...)` (not `Local::Missing`,
    which only applies to `STUB_DIR`), so unless a user explicitly routes
    `wl-paste`/`xclip` to an executor, it runs locally in the actor.
- **Display environment variables**:
  - Do **not** set fake `DISPLAY` or `WAYLAND_DISPLAY` by default, because fake
    values break headless browsers (Playwright/Chromium) and GUI-aware CLIs
    that probe display sockets.
  - Verify via live probe whether Claude Code on Linux invokes `xclip` or
    `wl-paste` without `DISPLAY`/`WAYLAND_DISPLAY`; if it requires one, see
    Open Question 2 below.

## Security & Isolation Model

| Threat | Mitigation |
| --- | --- |
| Compromised actor silently scrapes host clipboard in background | Default `images` mode only responds within **3 s** of a local `Ctrl+V` keystroke in the attached terminal; never responds while detached or idle. |
| Password / API key copied in another macOS app leaks to actor | Default `images` mode only exposes `image/*` MIME types; text paste continues to use Ghostty's native `Cmd+V` bracketed paste without granting clipboard read access. |
| Actor asks client to read arbitrary host files | `StageFile` is strictly **client-initiated** on local bracketed paste; the wire protocol has no guest→client file-read message. |
| Read-only viewer leaks clipboard or injects files | `--read-only` forces `clipboard = false` and `paste_files = false`; daemon and guest also reject `StageFile` and `ClipboardResponse` from read-only seats. |
| Multi-client attach broadcasts clipboard request to wrong user | `ClipboardHub` sends `ClipboardRequest` to the single most-recently-active writable seat only. |
| Actor tmpfs exhaustion or path traversal via `StageFile` | Guest strips path separators, sanitizes filename, enforces `20 MiB` per-file cap and `100 MiB` FIFO session eviction in `/tmp/needy-paste/` (`0700`, owned by run user). |
| Symlink / special file dragged or pasted locally | Client checks `metadata().is_file()`, image extension + magic bytes, and file size `<= 20 MiB` before reading. |

## Verification Plan

### Automated tests

1. **Relay unit tests (`crates/core-executor/src/relay/`)**:
   - `Ctrl+V` gesture window: allows `list_types` + `read` within 3 s across raw
     `0x16`, Kitty `\x1b[118;5u`, and `modifyOtherKeys`; denies outside window
     or when `clipboard == off`; filters out `text/plain` in `images` mode.
   - Bracketed paste staging: single path, Ghostty backslash-escaped spaces,
     single-quoted path, multi-file drop; fast-path pass-through for >4 KiB or
     multi-line pastes; pass-through for non-existent paths or non-images;
     fallback on `StageFileResponse.error` or unsupported server.
2. **Guest unit tests (`crates/core-actor/src/guest/`)**:
   - `wl-paste` and `xclip` CLI argument parsing (`--list-types`, `-t image/png`,
     `-selection clipboard -t TARGETS -o`, unsupported flags).
   - `AttachmentStore` filename sanitization, `0600` permissions, per-file cap,
     and `100 MiB` FIFO eviction.
   - `ClipboardHub` seat arbitration (active writable seat wins, read-only
     ignored, immediate failure when detached or on client disconnect, 3 s
     timeout).
3. **Daemon & bridge integration tests (`crates/daemon/src/`)**:
   - In-process `ProcessService::Exec` relay forwards `ClipboardRequest` /
     `ClipboardResponse` and `StageFileRequest` / `StageFileResponse` end-to-end
     both locally and across `bridge_test.rs`.
   - Read-only attach cannot stage files or answer clipboard requests.

### Live probe checklist (macOS Ghostty → actor running Claude Code)

Before claiming end-to-end support, verify on at least `macos-vz` (and remote
`linux-firecracker` if available):

1. Copy screenshot to macOS clipboard → press `Ctrl+V` in Ghostty → Claude Code
   attaches `[Image #1]` and can describe the image.
2. Drag a PNG with spaces in its filename from Finder into Ghostty → Claude
   Code attaches `[Image #1]` from `/tmp/needy-paste/...`.
3. Copy plain text to macOS clipboard → run `wl-paste` / `xclip -o` manually
   inside actor without `Ctrl+V` → denied (exit non-zero); `Cmd+V` still pastes
   text normally via Ghostty.
4. Open Vim inside actor with an image still on macOS clipboard → press `Ctrl+V`
   → enters visual-block mode cleanly without pasting a path.
5. Attach a second `--read-only` client → cannot stage files and never receives
   `ClipboardRequest`.

## Proposed Implementation Slices

1. **Slice 1 — Wire contract & drag-and-drop image staging (`StageFile`)**:
   - `proto/needy/v1/process.proto` (+ `make proto`), `api-client`,
     `api-server`, `daemon/src/relay`, gRPC message size audit.
   - Guest `AttachmentStore` in `TerminalService`.
   - Client relay bracketed-paste scanner + `--no-paste-files`.
   - Unit + daemon/bridge tests.
2. **Slice 2 — Controlled clipboard bridge (`Ctrl+V` image paste)**:
   - Guest `ClipboardHub`, `/run/needy/clipboard.sock`, `/run/needy/tools/{wl-paste,xclip}`
     symlinks, and `guest::clipboard_main` dispatch.
   - Client relay `Ctrl+V` gesture gate, `--clipboard <images|all|off>`, and
     macOS (`NSPasteboard`) + Linux (`wl-paste`/`xclip`) clipboard backends.
   - Unit + daemon/bridge tests + Ghostty/Claude Code live probe.
3. **Slice 3 (optional follow-up) — Audit trace events**:
   - Emit metadata-only `terminal.clipboard_read` and `terminal.file_staged`
     trace events (MIME type, byte size, status; never content or host paths).

## Open Questions

1. **macOS clipboard crate choice**: Use `arboard` / `objc2-app-kit` directly
   for zero-subprocess `NSPasteboard` PNG reads (adds macOS-only crate dep), or
   start with a lightweight `objc2-app-kit` binding / `osascript` fallback?
   Native `NSPasteboard` avoids ~100 ms latency and temp files and preserves
   original PNG bytes when already `public.png`.
2. **Claude Code's `DISPLAY` / `WAYLAND_DISPLAY` check on Linux**: Confirm via a
   quick live probe in an actor whether current Claude Code invokes `xclip` or
   `wl-paste` when neither `DISPLAY` nor `WAYLAND_DISPLAY` is set. If it gates
   on `DISPLAY` or `WAYLAND_DISPLAY`, decide whether to gate that env var behind
   a profile/actor option or only probe `xclip` first.
3. **Default for `--clipboard`**: Confirm `images` (gesture-gated, `image/*`
   only) is the right default for interactive TTY attach, vs requiring an
   explicit opt-in flag (`--clipboard=images`) or config setting.
4. **Slice ordering**: Start with Slice 1 (drag-and-drop) then Slice 2
   (`Ctrl+V` clipboard bridge), or implement Slice 2 first if `Ctrl+V`
   screenshot paste is the higher-priority daily pain point?
