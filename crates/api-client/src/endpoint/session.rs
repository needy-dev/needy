//! The client side of one RBEP session: the handshake, streams, credit
//! and liveness of spec §4, over any byte transport (the stdio binding of
//! spec §3: a big-endian `u32` length before each `Frame`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use needy_api_proto::rbep::v1::{self as rbep, Frame, frame};
use prost::Message;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Semaphore, mpsc};
use tokio_stream::StreamExt;
use tokio_util::codec::{FramedRead, LengthDelimitedCodec};
use tokio_util::sync::CancellationToken;

/// The frame limit every peer accepts, and what a `max_frame_bytes` of 0 means.
pub const MIN_FRAME_BYTES: usize = 1 << 20;
/// The largest frame this client accepts. File replies are at most this.
const OWN_FRAME_BYTES: usize = 16 << 20;
/// Spec §4: liveness.
const PING_INTERVAL: Duration = Duration::from_secs(15);
const MISSED_PONGS: usize = 3;

#[derive(Debug, thiserror::Error)]
pub enum SessionError {
  #[error("endpoint transport: {0}")]
  Io(#[from] std::io::Error),
  #[error("endpoint frame: {0}")]
  Decode(#[from] prost::DecodeError),
  #[error("the endpoint refused the session ({code:?}): {message}")]
  Refused {
    code: rbep::StatusCode,
    message: String,
  },
  #[error("the endpoint session ended: {0}")]
  Ended(String),
  #[error("endpoint protocol: {0}")]
  Protocol(String),
}

/// What the client says in `Hello`.
pub struct Hello {
  pub capabilities: Vec<String>,
  pub token: Vec<u8>,
}

/// The frame limit a peer stated, with 0 read as the minimum.
fn limit(stated: u32) -> usize {
  (stated as usize).max(MIN_FRAME_BYTES)
}

// NOTICE: spec §4 starts stream credit at 256 KiB, but a file response may be
// as large as the receiver's frame limit and cannot be split, so this
// implementation starts each window at the receiver's frame limit and the
// session at twice that. The same change is proposed to the spec.
fn initial_stream_credit(receiver_limit: usize) -> usize {
  receiver_limit
}
fn initial_session_credit(receiver_limit: usize) -> usize {
  2 * receiver_limit
}

/// Bytes a frame counts against credit (spec §4).
pub(crate) fn credited(frame: &Frame) -> usize {
  match &frame.body {
    Some(frame::Body::ExecInput(input)) => match &input.body {
      Some(rbep::exec_input::Body::Stdin(bytes)) => bytes.len(),
      _ => 0,
    },
    Some(frame::Body::ExecOutput(output)) => match &output.body {
      Some(rbep::exec_output::Body::Stdout(bytes) | rbep::exec_output::Body::Stderr(bytes)) => bytes.len(),
      _ => 0,
    },
    // The request or response itself, not the frame around it.
    Some(frame::Body::FsRequest(request)) => request.encoded_len(),
    Some(frame::Body::FsResponse(response)) => response.encoded_len(),
    _ => 0,
  }
}

/// One stream's delivery and its send credit.
struct Route {
  tx: mpsc::UnboundedSender<Frame>,
  credit: Arc<Semaphore>,
}

struct Inner {
  out: mpsc::UnboundedSender<Frame>,
  routes: Mutex<HashMap<u32, Route>>,
  next_stream: AtomicU32,
  welcome: rbep::Welcome,
  session_credit: Arc<Semaphore>,
  peer_limit: usize,
  ended: CancellationToken,
  reason: Mutex<Option<String>>,
  missed_pongs: AtomicUsize,
}

impl Inner {
  fn send_now(&self, stream: u32, body: frame::Body) {
    // The writer is gone once the session ended; a late frame has nowhere to go.
    let _ = self.out.send(Frame {
      stream,
      body: Some(body),
      extensions: HashMap::new(),
    });
  }

  fn end(&self, reason: String) {
    let mut held = self.reason.lock().unwrap_or_else(|e| e.into_inner());
    if held.is_none() {
      *held = Some(reason);
    }
    drop(held);
    self.ended.cancel();
    self.routes.lock().unwrap_or_else(|e| e.into_inner()).clear();
    self.session_credit.close();
  }

  fn reason(&self) -> String {
    self.reason.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_else(|| "ended".into())
  }
}

/// A connected RBEP session. Cloning shares it.
#[derive(Clone)]
pub struct Session {
  inner: Arc<Inner>,
}

impl Session {
  /// Says `Hello` over `io` and waits for `Welcome`.
  pub async fn connect<IO>(io: IO, hello: Hello) -> Result<Self, SessionError>
  where
    IO: AsyncRead + AsyncWrite + Send + 'static,
  {
    let (read, write) = tokio::io::split(io);
    let codec = LengthDelimitedCodec::builder().big_endian().length_field_type::<u32>().max_frame_length(OWN_FRAME_BYTES).new_codec();
    let mut reader = FramedRead::new(read, codec);
    let (out, out_rx) = mpsc::unbounded_channel::<Frame>();
    let ended = CancellationToken::new();
    tokio::spawn(write_frames(write, out_rx, ended.clone()));

    let _ = out.send(Frame {
      stream: 0,
      body: Some(frame::Body::Hello(rbep::Hello {
        versions: vec![rbep::Version { major: 1, minor: 0 }],
        implementation: Some(rbep::Implementation {
          name: "needy".into(),
          version: env!("CARGO_PKG_VERSION").into(),
        }),
        capabilities: hello.capabilities,
        extensions: Vec::new(),
        token: hello.token,
        max_frame_bytes: OWN_FRAME_BYTES as u32,
      })),
      extensions: HashMap::new(),
    });

    let first = match reader.next().await {
      Some(bytes) => Frame::decode(bytes?)?,
      None => {
        ended.cancel();
        return Err(SessionError::Ended("the server closed the transport before Welcome".into()));
      }
    };
    let welcome = match first.body {
      Some(frame::Body::Welcome(welcome)) if first.stream == 0 => welcome,
      Some(frame::Body::Close(close)) => {
        ended.cancel();
        return Err(SessionError::Refused {
          code: close.code(),
          message: close.message,
        });
      }
      other => {
        ended.cancel();
        return Err(SessionError::Protocol(format!("expected Welcome, got {other:?}")));
      }
    };
    let peer_limit = limit(welcome.max_frame_bytes);
    let inner = Arc::new(Inner {
      out,
      routes: Mutex::new(HashMap::new()),
      next_stream: AtomicU32::new(1),
      welcome,
      session_credit: Arc::new(Semaphore::new(initial_session_credit(peer_limit))),
      peer_limit,
      ended,
      reason: Mutex::new(None),
      missed_pongs: AtomicUsize::new(0),
    });
    tokio::spawn(read_frames(reader, inner.clone()));
    tokio::spawn(ping(inner.clone()));
    Ok(Self { inner })
  }

  pub fn welcome(&self) -> &rbep::Welcome {
    &self.inner.welcome
  }

  pub fn granted(&self, capability: &str) -> bool {
    self.inner.welcome.capabilities.iter().any(|c| c == capability)
  }

  /// The server's frame limit: no frame this client sends may exceed it.
  pub fn peer_frame_limit(&self) -> usize {
    self.inner.peer_limit
  }

  pub fn is_ended(&self) -> bool {
    self.inner.ended.is_cancelled()
  }

  /// Resolves when the session ends.
  pub async fn ended(&self) -> String {
    self.inner.ended.cancelled().await;
    self.inner.reason()
  }

  /// Opens a client stream (an odd ID, spec §4) with `kind`.
  pub fn open(&self, kind: rbep::stream_open::Kind) -> Result<Stream, SessionError> {
    if self.is_ended() {
      return Err(SessionError::Ended(self.inner.reason()));
    }
    let id = self.inner.next_stream.fetch_add(2, Ordering::SeqCst);
    let (tx, rx) = mpsc::unbounded_channel();
    let credit = Arc::new(Semaphore::new(initial_stream_credit(self.inner.peer_limit)));
    self.inner.routes.lock().unwrap_or_else(|e| e.into_inner()).insert(
      id,
      Route {
        tx,
        credit: credit.clone(),
      },
    );
    self.inner.send_now(id, frame::Body::Open(rbep::StreamOpen { kind: Some(kind) }));
    Ok(Stream {
      sender: StreamSender {
        id,
        inner: self.inner.clone(),
        credit,
      },
      receiver: StreamReceiver {
        id,
        inner: self.inner.clone(),
        rx,
      },
    })
  }

  /// Ends the session with a status.
  pub fn close(&self, code: rbep::StatusCode, message: &str) {
    self.inner.send_now(
      0,
      frame::Body::Close(rbep::StreamClose {
        code: code.into(),
        message: message.into(),
      }),
    );
    self.inner.end(message.into());
  }
}

/// A client stream; split it to send and receive from separate tasks.
pub struct Stream {
  pub sender: StreamSender,
  pub receiver: StreamReceiver,
}

#[derive(Clone)]
pub struct StreamSender {
  id: u32,
  inner: Arc<Inner>,
  credit: Arc<Semaphore>,
}

impl StreamSender {
  pub fn id(&self) -> u32 {
    self.id
  }

  /// Sends a frame body, waiting for stream and session credit first when it
  /// carries data.
  pub async fn send(&self, body: frame::Body) -> Result<(), SessionError> {
    let frame = Frame {
      stream: self.id,
      body: Some(body),
      extensions: HashMap::new(),
    };
    let bytes = credited(&frame);
    let permits = if bytes > 0 {
      let n = u32::try_from(bytes).map_err(|_| SessionError::Protocol("a frame larger than 4 GiB".into()))?;
      let ended = || SessionError::Ended(self.inner.reason());
      // Keep both permits alive until both are acquired and the frame is
      // enqueued; if cancelled mid-wait, dropping the first permit refunds
      // stream credit automatically.
      let stream_permit = tokio::select! {
        acquired = self.credit.acquire_many(n) => acquired.map_err(|_| ended())?,
        () = self.inner.ended.cancelled() => return Err(ended()),
      };
      let session_permit = tokio::select! {
        acquired = self.inner.session_credit.acquire_many(n) => acquired.map_err(|_| ended())?,
        () = self.inner.ended.cancelled() => return Err(ended()),
      };
      Some((stream_permit, session_permit))
    } else {
      None
    };
    if self.inner.out.send(frame).is_err() {
      return Err(SessionError::Ended(self.inner.reason()));
    }
    if let Some((stream_permit, session_permit)) = permits {
      stream_permit.forget();
      session_permit.forget();
    }
    Ok(())
  }

  /// Ends the stream with a status (spec §4).
  pub fn close(&self, code: rbep::StatusCode, message: &str) {
    if self.inner.routes.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.id).is_some() {
      self.inner.send_now(
        self.id,
        frame::Body::Close(rbep::StreamClose {
          code: code.into(),
          message: message.into(),
        }),
      );
    }
  }
}

pub struct StreamReceiver {
  id: u32,
  inner: Arc<Inner>,
  rx: mpsc::UnboundedReceiver<Frame>,
}

impl StreamReceiver {
  /// The next frame on this stream, its `Close` last; `None` after that or
  /// when the session ends. Credit for a data frame is returned as it is
  /// taken (spec §4).
  // A frame's session credit comes back exactly once: here, in `Drop` if the
  // frame is still queued, or in `read_frames` if no receiver takes it.
  // Credit that never comes back stops the whole session.
  // REVIEW(endpoint-credit): unread streams can hold all session credit and
  // stall the other streams, which spec §4 rules out. Returning it on receipt
  // fixes that but bounds buffering per stream, not per session; re-open when
  // §4 says which one the session window bounds.
  pub async fn recv(&mut self) -> Option<Frame> {
    let frame = self.rx.recv().await?;
    let bytes = credited(&frame) as u64;
    if bytes > 0 {
      self.inner.send_now(self.id, frame::Body::Credit(rbep::Credit { bytes }));
      self.inner.send_now(0, frame::Body::Credit(rbep::Credit { bytes }));
    }
    Some(frame)
  }

  /// Why the session ended, once it did.
  pub fn session_reason(&self) -> Option<String> {
    self.inner.ended.is_cancelled().then(|| self.inner.reason())
  }
}

impl Drop for StreamReceiver {
  fn drop(&mut self) {
    // NOTICE: `close` does not wait out a send already under way (tokio-1.54.1
    // `src/sync/mpsc/unbounded.rs:352-353`), and `drop` cannot await one.
    // `read_frames` sends only under this lock, so while it is held
    // `try_recv` sees every sent frame, and later sends fail.
    let _routes = self.inner.routes.lock().unwrap_or_else(|e| e.into_inner());
    self.rx.close();
    let mut bytes = 0u64;
    while let Ok(frame) = self.rx.try_recv() {
      bytes += credited(&frame) as u64;
    }
    if bytes > 0 {
      self.inner.send_now(0, frame::Body::Credit(rbep::Credit { bytes }));
    }
  }
}

/// Writes queued frames, all that are queued at once in one write.
async fn write_frames<W: AsyncWrite + Send + Unpin + 'static>(
  mut write: W,
  mut rx: mpsc::UnboundedReceiver<Frame>,
  ended: CancellationToken,
) {
  let mut buffer = Vec::new();
  loop {
    // Queued frames go first, so a `Close` queued as the session ends is written.
    let first = tokio::select! {
      biased;
      frame = rx.recv() => frame,
      () = ended.cancelled() => rx.try_recv().ok(),
    };
    let Some(first) = first else { break };
    buffer.clear();
    let mut next = Some(first);
    while let Some(frame) = next {
      let length = frame.encoded_len();
      buffer.extend_from_slice(&(length as u32).to_be_bytes());
      // Encoding into a Vec cannot fail for lack of room.
      let _ = frame.encode(&mut buffer);
      next = rx.try_recv().ok();
    }
    if write.write_all(&buffer).await.is_err() || write.flush().await.is_err() {
      ended.cancel();
      break;
    }
  }
  // The server sees the end of its input; a failure means it is gone already.
  let _ = write.shutdown().await;
}

async fn read_frames<R: AsyncRead + Send + Unpin + 'static>(mut reader: FramedRead<R, LengthDelimitedCodec>, inner: Arc<Inner>) {
  let reason = loop {
    let bytes = tokio::select! {
      next = reader.next() => next,
      () = inner.ended.cancelled() => break inner.reason(),
    };
    let frame = match bytes {
      Some(Ok(bytes)) => match Frame::decode(bytes) {
        Ok(frame) => frame,
        Err(e) => break format!("undecodable frame: {e}"),
      },
      Some(Err(e)) => break format!("transport: {e}"),
      None => break "the server closed the transport".into(),
    };
    if frame.stream == 0 {
      match frame.body {
        Some(frame::Body::Credit(credit)) => inner.session_credit.add_permits(credit.bytes as usize),
        Some(frame::Body::Ping(ping)) => inner.send_now(
          0,
          frame::Body::Pong(rbep::Pong {
            timestamp_ms: ping.timestamp_ms,
          }),
        ),
        Some(frame::Body::Pong(_)) => inner.missed_pongs.store(0, Ordering::SeqCst),
        Some(frame::Body::Close(close)) => break format!("the server ended the session ({:?}): {}", close.code(), close.message),
        other => break format!("unexpected frame on stream 0: {other:?}"),
      }
      continue;
    }
    let mut routes = inner.routes.lock().unwrap_or_else(|e| e.into_inner());
    match &frame.body {
      Some(frame::Body::Credit(credit)) => {
        if let Some(route) = routes.get(&frame.stream) {
          route.credit.add_permits(credit.bytes as usize);
        }
      }
      Some(frame::Body::Close(_)) => {
        if let Some(route) = routes.remove(&frame.stream) {
          let _ = route.tx.send(frame);
        }
      }
      _ => {
        // A frame for a stream this client already closed crossed its close.
        // It is never read, nor is a frame whose receiver is gone, so its
        // session credit comes back here, as RFC 9113 §6.9 has HTTP/2 do.
        let bytes = credited(&frame) as u64;
        let delivered = routes.get(&frame.stream).is_some_and(|route| route.tx.send(frame).is_ok());
        if !delivered && bytes > 0 {
          inner.send_now(0, frame::Body::Credit(rbep::Credit { bytes }));
        }
      }
    }
  };
  tracing::debug!(%reason, "endpoint session ended");
  inner.end(reason);
}

async fn ping(inner: Arc<Inner>) {
  let mut interval = tokio::time::interval(PING_INTERVAL);
  interval.tick().await;
  loop {
    tokio::select! {
      _ = interval.tick() => {}
      () = inner.ended.cancelled() => return,
    }
    if inner.missed_pongs.fetch_add(1, Ordering::SeqCst) >= MISSED_PONGS {
      inner.end(format!("{MISSED_PONGS} pings were not answered"));
      return;
    }
    let now = needy_common::time::now_ms();
    inner.send_now(0, frame::Body::Ping(rbep::Ping { timestamp_ms: now }));
  }
}
