//! Bidirectional `needy.v1` (`FsService.Session`) <-> `rbep.v1` (`boxide-fs`)
//! stream bridge for the actor-side FUSE3 client.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use boxide_fs::client::{ConnectedSession, FsClient};
use boxide_fs::wire::errno;
use futures_util::{Stream, StreamExt as _};
use needy_api_proto::rbep::v1 as rbep;
use needy_api_proto::v1;
use needy_core_executor::fs::wire::{self, InboundFrame};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

const BRIDGE_QUEUE: usize = 64;

/// Shared handle allowing the inbound `needy.v1` stream reader to immediately
/// cancel the [`FsClient`] on server-initiated `FsForceUnmount` without waiting
/// for the reconnect window to expire.
#[derive(Clone, Default)]
pub(crate) struct ForceUnmountHandle {
  triggered: Arc<AtomicBool>,
  reason: Arc<Mutex<Option<String>>>,
  client: Arc<OnceLock<Weak<FsClient>>>,
}

impl ForceUnmountHandle {
  /// Binds `client` to this handle. If `FsForceUnmount` already arrived before
  /// the client was constructed, cancels `client` immediately.
  pub(crate) fn attach(&self, client: &Arc<FsClient>) {
    let _ = self.client.set(Arc::downgrade(client));
    if self.triggered.load(Ordering::Acquire) {
      client.cancel();
    }
  }

  /// Records a server-initiated `FsForceUnmount` and cancels the attached
  /// [`FsClient`] immediately.
  pub(crate) fn trigger(&self, reason: String) {
    *self.reason.lock().unwrap_or_else(|e| e.into_inner()) = Some(reason);
    self.triggered.store(true, Ordering::Release);
    if let Some(client) = self.client.get().and_then(Weak::upgrade) {
      client.cancel();
    }
  }

  /// Returns `true` once `FsForceUnmount` has been observed on any session.
  pub(crate) fn is_triggered(&self) -> bool {
    self.triggered.load(Ordering::Acquire)
  }

  #[cfg(test)]
  pub(crate) fn reason(&self) -> Option<String> {
    self.reason.lock().unwrap_or_else(|e| e.into_inner()).clone()
  }
}

/// Sends the initial `id = 0` `FsMount` request on a freshly opened `needy.v1`
/// session stream and spawns background tasks translating `rbep.v1` frames to
/// and from `needy.v1`.
///
/// The returned [`ConnectedSession`] yields the server's `id = 0` `FsMounted`
/// reply as its first frame, matching [`FsClient::read_mounted`] and
/// [`boxide_fs::client::SessionConnector`].
pub(crate) async fn bridge_session<S, E>(
  needy_tx: mpsc::Sender<v1::SessionRequest>,
  mut needy_rx: S,
  mount_req: v1::FsMount,
  force_unmount: ForceUnmountHandle,
) -> boxide_fs::Result<ConnectedSession>
where
  S: Stream<Item = Result<v1::SessionResponse, E>> + Unpin + Send + 'static,
  E: std::fmt::Display + Send + 'static,
{
  if force_unmount.is_triggered() {
    return Err(boxide_fs::Error::backend(errno::EIO, "fs session force-unmounted"));
  }

  needy_tx
    .send(v1::SessionRequest {
      id: 0,
      body: Some(v1::session_request::Body::Mount(mount_req)),
    })
    .await
    .map_err(|_| boxide_fs::Error::backend(errno::EIO, "fs session closed before FsMount"))?;

  let (rbep_req_tx, mut rbep_req_rx) = mpsc::channel::<rbep::FsRequest>(BRIDGE_QUEUE);
  let (rbep_resp_tx, rbep_resp_rx) = mpsc::channel::<boxide_fs::Result<rbep::FsResponse>>(BRIDGE_QUEUE);
  let (local_err_tx, mut local_err_rx) = mpsc::channel::<rbep::FsResponse>(16);

  let outbound = tokio::spawn(async move {
    while let Some(req) = rbep_req_rx.recv().await {
      let id = req.id;
      match wire::request_from_rbep(req) {
        Ok(needy_req) => {
          if needy_tx.send(needy_req).await.is_err() {
            break;
          }
        }
        Err(code) => {
          let err_resp = rbep::FsResponse {
            id,
            body: Some(rbep::fs_response::Body::Error(rbep::FsError {
              errno: code,
              message: "path is not valid UTF-8".into(),
            })),
          };
          if local_err_tx.send(err_resp).await.is_err() {
            break;
          }
        }
      }
    }
  });

  tokio::spawn(async move {
    let mut local_err_open = true;
    loop {
      tokio::select! {
        item = needy_rx.next() => {
          match item {
            Some(Ok(resp)) => match wire::response_to_rbep(resp) {
              InboundFrame::Response(r) => {
                if rbep_resp_tx.send(Ok(r)).await.is_err() {
                  break;
                }
              }
              InboundFrame::ForceUnmount(reason) => {
                tracing::info!("fs session force-unmounted by server: {reason}");
                force_unmount.trigger(reason);
                break;
              }
              InboundFrame::Ignore => {}
            },
            Some(Err(err)) => {
              let _ = rbep_resp_tx.send(Err(boxide_fs::Error::backend(errno::EIO, err.to_string()))).await;
              break;
            }
            None => break,
          }
        }
        err_resp = local_err_rx.recv(), if local_err_open => {
          match err_resp {
            Some(r) => {
              if rbep_resp_tx.send(Ok(r)).await.is_err() {
                break;
              }
            }
            None => local_err_open = false,
          }
        }
      }
    }
    outbound.abort();
  });

  Ok((rbep_req_tx, Box::pin(ReceiverStream::new(rbep_resp_rx))))
}
