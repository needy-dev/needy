//! Interactive actor terminal extensions: client-initiated attachment staging
//! (`StageFile`) and seat-aware clipboard bridging (`ClipboardRequest` /
//! `ClipboardResponse`) over the existing `ProcessService::Exec` stream.
//!
//! Compiled on all Unix hosts so the full gRPC wrapper, attachment store,
//! clipboard hub and shim parser are unit-tested on macOS and Linux alike;
//! guest `init` mounts the socket and installs `/run/needy/tools/{wl-paste,xclip}`
//! on Linux actors.

pub mod attachments;
pub mod clipboard;
pub mod programs;
pub mod sessions;
pub mod shim;

use std::sync::Arc;

use futures_util::{StreamExt as _, stream};
use needy_api_proto::v1::process_service_server::ProcessService;
use needy_api_proto::v1::{
  ExecRequest, ExecResponse, KillProcessRequest, KillProcessResponse, ListProcessesRequest, ListProcessesResponse, StageFileResponse,
  exec_request, exec_response,
};
use needy_core_executor::service::{ExecStream, ExecutorService};
use tokio::sync::{Notify, mpsc};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status, Streaming};

pub use attachments::{AttachmentStore, MAX_ATTACHMENT_BYTES, MAX_SESSION_BYTES};
pub use clipboard::{CLIPBOARD_TIMEOUT, ClipboardHub, ClipboardSeat};
pub use shim::Tool as ClipboardTool;

/// Guest directory holding clipboard shims (`wl-paste`, `xclip`), separate
/// from route stubs (`/run/needy/bin`) so the routing proxy never treats them
/// as missing route placeholders.
pub const TOOLS_DIR: &str = "/run/needy/tools";
/// Local Unix socket served by guest init for `wl-paste` / `xclip` shims.
pub const CLIPBOARD_SOCKET: &str = "/run/needy/clipboard.sock";
/// Ephemeral directory where client-staged attachments land inside the actor.
// NOTICE: session creation and TempDir cleanup run on the guest runtime.
// Hybrid /tmp needs FUSE replies from that same runtime, so even actor-local
// overlay entries can deadlock it. Keep internal staging on native /run tmpfs.
pub const PASTE_DIR: &str = "/run/needy/attachments";

/// Wraps an actor driving program's [`ExecutorService`] to:
/// - release the interactive start gate on the first attach,
/// - advertise `supports_stage_file = true` on `ExecStarted`,
/// - handle `ExecRequest::StageFile` into [`AttachmentStore`], and
/// - route `ClipboardRequest` / `ClipboardResponse` through [`ClipboardHub`]
///   for writable clipboard-capable clients.
pub struct TerminalService {
  pub sessions: sessions::Sessions,
  /// Present only in guest init; test terminals may omit it.
  pub programs: Option<programs::Programs>,
  pub processes: ExecutorService,
  pub start: Arc<Notify>,
  pub clipboard: Arc<ClipboardHub>,
  pub attachments: Arc<AttachmentStore>,
}

#[tonic::async_trait]
impl ProcessService for TerminalService {
  type ExecStream = ExecStream;

  async fn exec(&self, request: Request<Streaming<ExecRequest>>) -> Result<Response<Self::ExecStream>, Status> {
    let mut inbound = request.into_inner();
    let mut first = inbound.message().await?.ok_or_else(|| Status::invalid_argument("empty request stream"))?;
    let actor_start = matches!(&first.payload, Some(exec_request::Payload::ActorStart(_)));
    let session = match &first.payload {
      Some(exec_request::Payload::ActorStart(_)) => Some(self.sessions.create()?),
      Some(exec_request::Payload::Attach(attach)) => self.sessions.get(&attach.process_id),
      _ => None,
    };
    let notify_start =
      matches!(&first.payload, Some(exec_request::Payload::Attach(attach)) if self.sessions.get(&attach.process_id).is_none());
    first.payload = match first.payload.take() {
      Some(exec_request::Payload::ActorStart(start)) => {
        let programs = self.programs.as_ref().ok_or_else(|| Status::failed_precondition("this terminal does not support actor programs"))?;
        let mut start = programs.prepare(start)?;
        start.env.insert(sessions::SOCKET_ENV.into(), session.as_ref().unwrap().socket.display().to_string());
        Some(exec_request::Payload::Start(start))
      }
      other => other,
    };
    let (read_only, clipboard_enabled) = match &first.payload {
      Some(exec_request::Payload::Attach(attach)) => (attach.read_only, attach.clipboard && !attach.read_only),
      Some(exec_request::Payload::Start(start)) if actor_start => (false, start.tty.is_some() && !start.detach),
      _ => (false, false),
    };

    let (sideband_tx, mut sideband_rx) = mpsc::channel::<ExecResponse>(32);
    let selected_clipboard = session.as_ref().map_or_else(|| self.clipboard.clone(), |session| session.clipboard.clone());
    let selected_attachments = session.as_ref().map_or_else(|| self.attachments.clone(), |session| session.attachments.clone());
    let seat = if clipboard_enabled {
      Some(selected_clipboard.register(sideband_tx.clone()))
    } else {
      None
    };
    let seat_id = seat.as_ref().map(ClipboardSeat::id);
    let clipboard = selected_clipboard;
    let attachments = selected_attachments;
    let sideband_for_in = sideband_tx.clone();
    let rest = stream::unfold(
      (inbound, seat_id, clipboard, attachments, sideband_for_in, read_only),
      |(mut inbound, seat_id, clipboard, attachments, sideband_tx, read_only)| async move {
        loop {
          let item = inbound.message().await.transpose()?;
          match item {
            Ok(ExecRequest {
              payload: Some(exec_request::Payload::ClipboardResponse(response)),
            }) => {
              if let Some(seat_id) = seat_id {
                clipboard.respond(seat_id, response);
              }
              continue;
            }
            Ok(ExecRequest {
              payload: Some(exec_request::Payload::StageFile(request)),
            }) => {
              let response = if read_only {
                StageFileResponse {
                  id: request.id,
                  path: String::new(),
                  error: "read-only clients cannot stage files".into(),
                }
              } else {
                let store = attachments.clone();
                let id = request.id;
                let filename = request.filename;
                let data = request.data;
                let staged = tokio::task::spawn_blocking(move || store.stage(&filename, &data)).await;
                match staged {
                  Ok(Ok(path)) => StageFileResponse {
                    id,
                    path: path.to_string_lossy().into_owned(),
                    error: String::new(),
                  },
                  Ok(Err(error)) => StageFileResponse {
                    id,
                    path: String::new(),
                    error,
                  },
                  Err(e) => StageFileResponse {
                    id,
                    path: String::new(),
                    error: format!("attachment staging task failed: {e}"),
                  },
                }
              };
              let wire = ExecResponse {
                diagnostic: None,
                payload: Some(exec_response::Payload::StageFileResponse(response)),
              };
              if sideband_tx.send(wire).await.is_err() {
                return None;
              }
              continue;
            }
            Ok(message) => {
              if let Some(seat_id) = seat_id
                && matches!(message.payload, Some(exec_request::Payload::Stdin(_)))
              {
                clipboard.touch(seat_id);
              }
              return Some((Ok(message), (inbound, seat_id, clipboard, attachments, sideband_tx, read_only)));
            }
            Err(status) => return Some((Err(status), (inbound, seat_id, clipboard, attachments, sideband_tx, read_only))),
          }
        }
      },
    );

    // Drop the local clone so `sideband_rx` closes once the seat and inbound
    // stream are gone.
    drop(sideband_tx);

    let chained = stream::once(async move { Ok(first) }).chain(rest);
    let mut base = self.processes.open(Box::pin(chained)).await?;
    if notify_start {
      self.start.notify_one();
    }
    let sessions = self.sessions.clone();
    let host = self.processes.host.clone();

    // Merge the process's output stream with this client's private sideband
    // (`ClipboardRequest` and `StageFileResponse`). Holding `seat` solely in
    // this task guarantees it unregisters immediately when the client or
    // process ends.
    let (out_tx, out_rx) = mpsc::channel::<Result<ExecResponse, Status>>(64);
    tokio::spawn(async move {
      let _seat = seat;
      let mut sideband_open = true;
      loop {
        tokio::select! {
          item = base.next() => {
            let Some(mut item) = item else {
              break;
            };
            if let Ok(ExecResponse {
              payload: Some(exec_response::Payload::Started(ref mut started)),
              ..
            }) = item
            {
              started.supports_stage_file = true;
              if actor_start && let Some(session) = &session {
                sessions.insert(started.process_id.clone(), session.clone());
                if let Some(process) = host.get(&started.process_id) {
                  let sessions = sessions.clone();
                  let id = started.process_id.clone();
                  tokio::spawn(async move { process.wait().await; sessions.remove(&id); });
                }
              }
            }
            if out_tx.send(item).await.is_err() {
              break;
            }
          }
          sideband = sideband_rx.recv(), if sideband_open => {
            let Some(message) = sideband else {
              sideband_open = false;
              continue;
            };
            if out_tx.send(Ok(message)).await.is_err() {
              break;
            }
          }
          () = out_tx.closed() => break,
        }
      }
    });

    Ok(Response::new(Box::pin(ReceiverStream::new(out_rx))))
  }

  async fn list_terminals(
    &self,
    _request: Request<needy_api_client::proto::v1::ListTerminalsRequest>,
  ) -> Result<Response<needy_api_client::proto::v1::ListTerminalsResponse>, Status> {
    Err(Status::unimplemented("terminal discovery is served by the control plane"))
  }

  async fn list_processes(&self, request: Request<ListProcessesRequest>) -> Result<Response<ListProcessesResponse>, Status> {
    self.processes.list_processes(request).await
  }

  async fn kill_process(&self, request: Request<KillProcessRequest>) -> Result<Response<KillProcessResponse>, Status> {
    self.processes.kill_process(request).await
  }
}

#[cfg(test)]
#[path = "mod_test.rs"]
mod tests;
