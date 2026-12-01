//! Seat-aware clipboard router inside an actor and its local Unix socket
//! server (`/run/needy/clipboard.sock`).
//!
//! Guest shims (`wl-paste` / `xclip`) send a length-prefixed protobuf
//! [`ClipboardRequest`] over the local Unix socket; [`ClipboardHub`] routes it
//! to the single most-recently-active writable client that advertised
//! `clipboard = true` on `ExecAttach`, and returns its [`ClipboardResponse`].

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use needy_api_proto::v1::{ClipboardRequest, ClipboardResponse, ClipboardStatus, ExecResponse, exec_response};
use prost::Message as _;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::attachments::MAX_ATTACHMENT_BYTES;

/// How long a guest shim waits for the active client to answer a clipboard
/// request before failing cleanly. Accommodates macOS Retina TIFF-to-PNG
/// encoding and multi-megabyte uploads (up to 20 MiB) over remote SSH/WAN
/// links.
pub const CLIPBOARD_TIMEOUT: Duration = Duration::from_secs(60);

/// Maximum IPC frame accepted over `/run/needy/clipboard.sock` (payload cap +
/// protobuf overhead).
pub const MAX_IPC_FRAME: usize = MAX_ATTACHMENT_BYTES + 1024 * 1024;

struct Seat {
  id: u64,
  active: u64,
  tx: mpsc::Sender<ExecResponse>,
}

struct Pending {
  seat_id: u64,
  reply: oneshot::Sender<ClipboardResponse>,
}

#[derive(Default)]
struct State {
  next_seat: u64,
  clock: u64,
  next_request: u64,
  seats: Vec<Seat>,
  pending: HashMap<u64, Pending>,
}

/// Routes clipboard requests from guest shims to the currently active writable
/// attached client.
pub struct ClipboardHub {
  state: Mutex<State>,
  timeout: Duration,
}

impl Default for ClipboardHub {
  fn default() -> Self {
    Self::with_timeout(CLIPBOARD_TIMEOUT)
  }
}

impl ClipboardHub {
  pub fn with_timeout(timeout: Duration) -> Self {
    Self {
      state: Mutex::new(State::default()),
      timeout,
    }
  }

  /// Registers a writable clipboard-capable attached client. Dropping the
  /// returned [`ClipboardSeat`] unregisters it and cancels any pending
  /// clipboard requests routed to it.
  pub fn register(self: &Arc<Self>, tx: mpsc::Sender<ExecResponse>) -> ClipboardSeat {
    let id = {
      let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
      state.next_seat += 1;
      state.clock += 1;
      let id = state.next_seat;
      let active = state.clock;
      state.seats.push(Seat { id, active, tx });
      id
    };
    ClipboardSeat {
      hub: self.clone(),
      id,
    }
  }

  /// Marks `seat_id` as the most recently active client (called on `Stdin`).
  pub fn touch(&self, seat_id: u64) {
    let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
    state.clock += 1;
    let clock = state.clock;
    if let Some(seat) = state.seats.iter_mut().find(|s| s.id == seat_id) {
      seat.active = clock;
    }
  }

  /// Delivers a client's [`ClipboardResponse`] to the waiting guest shim.
  /// Responses whose `id` belongs to another seat are ignored.
  pub fn respond(&self, seat_id: u64, response: ClipboardResponse) {
    let pending = {
      let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
      match state.pending.get(&response.id) {
        Some(entry) if entry.seat_id == seat_id => state.pending.remove(&response.id),
        _ => None,
      }
    };
    if let Some(pending) = pending {
      let _ = pending.reply.send(response);
    }
  }

  /// Asks the most recently active writable client for clipboard types or data.
  pub async fn request(&self, mime_types: Vec<String>, max_bytes: u32) -> ClipboardResponse {
    let max_bytes = if max_bytes == 0 {
      0
    } else {
      max_bytes.min(MAX_ATTACHMENT_BYTES as u32)
    };
    let (id, seat_tx, rx) = {
      let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
      let Some(seat) = state.seats.iter().max_by_key(|s| s.active) else {
        return empty_response(0, "no clipboard-capable client attached");
      };
      let seat_id = seat.id;
      let seat_tx = seat.tx.clone();
      state.next_request += 1;
      let id = state.next_request;
      let (tx, rx) = oneshot::channel();
      state.pending.insert(id, Pending { seat_id, reply: tx });
      (id, seat_tx, rx)
    };

    let wire = ExecResponse {
      diagnostic: None,
      payload: Some(exec_response::Payload::ClipboardRequest(ClipboardRequest {
        id,
        mime_types,
        max_bytes,
      })),
    };
    if seat_tx.send(wire).await.is_err() {
      self.remove_pending(id);
      return empty_response(id, "attached client disconnected");
    }

    match tokio::time::timeout(self.timeout, rx).await {
      Ok(Ok(response)) => response,
      Ok(Err(_)) => empty_response(id, "attached client disconnected"),
      Err(_) => {
        self.remove_pending(id);
        error_response(id, "clipboard request timed out")
      }
    }
  }

  fn remove_pending(&self, id: u64) {
    let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
    state.pending.remove(&id);
  }

  fn unregister(&self, seat_id: u64) {
    let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
    state.seats.retain(|s| s.id != seat_id);
    // Dropping each pending `oneshot::Sender` wakes the waiting shim at once.
    state.pending.retain(|_, p| p.seat_id != seat_id);
  }
}

/// RAII handle for one registered clipboard-capable client seat.
pub struct ClipboardSeat {
  hub: Arc<ClipboardHub>,
  id: u64,
}

impl ClipboardSeat {
  pub fn id(&self) -> u64 {
    self.id
  }

  pub fn touch(&self) {
    self.hub.touch(self.id);
  }

  pub fn respond(&self, response: ClipboardResponse) {
    self.hub.respond(self.id, response);
  }
}

impl Drop for ClipboardSeat {
  fn drop(&mut self) {
    self.hub.unregister(self.id);
  }
}

fn empty_response(id: u64, error: &str) -> ClipboardResponse {
  ClipboardResponse {
    id,
    status: ClipboardStatus::Empty.into(),
    available_mime_types: Vec::new(),
    mime_type: String::new(),
    data: Vec::new(),
    error: error.into(),
  }
}

fn error_response(id: u64, error: &str) -> ClipboardResponse {
  ClipboardResponse {
    id,
    status: ClipboardStatus::Error.into(),
    available_mime_types: Vec::new(),
    mime_type: String::new(),
    data: Vec::new(),
    error: error.into(),
  }
}

/// Binds the local clipboard IPC socket at `path`, owned by `owner` when set,
/// mode `0600`.
pub fn bind_socket(path: &Path, owner: Option<(u32, u32)>) -> Result<UnixListener> {
  if let Some(parent) = path.parent() {
    std::fs::create_dir_all(parent).with_context(|| format!("cannot create {}", parent.display()))?;
  }
  if let Err(e) = std::fs::remove_file(path)
    && e.kind() != std::io::ErrorKind::NotFound
  {
    tracing::warn!("cannot remove stale clipboard socket {}: {e}", path.display());
  }
  let listener = UnixListener::bind(path).with_context(|| format!("cannot bind clipboard socket {}", path.display()))?;
  if let Some((uid, gid)) = owner {
    std::os::unix::fs::chown(path, Some(uid), Some(gid)).with_context(|| format!("cannot give {} to {uid}:{gid}", path.display()))?;
  }
  std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).with_context(|| format!("cannot restrict {}", path.display()))?;
  Ok(listener)
}

/// Serves clipboard IPC requests on `listener` until `cancel` fires.
pub async fn serve_socket(listener: UnixListener, hub: Arc<ClipboardHub>, cancel: CancellationToken) {
  loop {
    let accepted = tokio::select! {
      accepted = listener.accept() => accepted,
      () = cancel.cancelled() => break,
    };
    let (stream, _) = match accepted {
      Ok(pair) => pair,
      Err(e) => {
        tracing::debug!("clipboard socket accept failed: {e}");
        continue;
      }
    };
    let hub = hub.clone();
    tokio::spawn(async move {
      if let Err(e) = handle_connection(stream, &hub).await {
        tracing::debug!("clipboard IPC connection failed: {e}");
      }
    });
  }
}

async fn handle_connection(mut stream: UnixStream, hub: &ClipboardHub) -> Result<()> {
  let raw = read_frame(&mut stream, 64 * 1024).await?;
  let request = ClipboardRequest::decode(raw.as_slice()).context("invalid clipboard IPC request")?;
  let response = hub.request(request.mime_types, request.max_bytes).await;
  let encoded = response.encode_to_vec();
  write_frame(&mut stream, &encoded).await
}

async fn read_frame(stream: &mut UnixStream, max_len: usize) -> Result<Vec<u8>> {
  let mut header = [0u8; 4];
  stream.read_exact(&mut header).await.context("reading IPC frame length")?;
  let len = u32::from_be_bytes(header) as usize;
  if len > max_len {
    anyhow::bail!("IPC frame {len} bytes exceeds limit {max_len}");
  }
  let mut buf = vec![0u8; len];
  stream.read_exact(&mut buf).await.context("reading IPC frame body")?;
  Ok(buf)
}

async fn write_frame(stream: &mut UnixStream, bytes: &[u8]) -> Result<()> {
  let len = u32::try_from(bytes.len()).context("IPC frame exceeds u32")?;
  stream.write_all(&len.to_be_bytes()).await.context("writing IPC frame length")?;
  stream.write_all(bytes).await.context("writing IPC frame body")?;
  stream.flush().await.context("flushing IPC frame")
}
