//! An [`Executor`] served by an endpoint: needy's process requests are
//! translated to RBEP exec streams, and its file sessions to RBEP file
//! streams ([`super::fs`]). The daemon is the RBEP client (spec §12).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use needy_api_proto::rbep::v1::{self as rbep, frame};
use needy_api_proto::v1::{
  ExecExited, ExecRequest, ExecResponse, ExecStart, ExecStarted, KillProcessRequest, ListProcessesRequest, ListProcessesResponse,
  ProcessInfo, exec_request, exec_response,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio_stream::wrappers::ReceiverStream;
use tonic::Status;

use crate::{Executor, FsSession, Responses};
use boxide_rbep::{Hello, Session, SessionError, Stream, StreamSender};

/// What the daemon asks an endpoint for (spec §7). It runs commands
/// with or without a terminal and mounts the executor's files writable.
// TODO(endpoint-exec-hold): `exec.hold` is not asked for: needy's detach and
// attach map onto it, but the first server does not offer it yet.
const WANTED: &[&str] = &[
  "exec",
  "exec.pty",
  "exec.pgroup",
  "exec.signals.posix",
  "fs",
  "fs.write",
  "fs.symlink",
  "fs.symlink-dangling",
  "fs.link",
  "fs.prefetch-tree",
  "fs.mode-bits",
  "fs.case-sensitive",
  "fs.unlink-open",
  "fs.rename-replace-open",
  "fs.watch",
];

/// Stdin is sent in pieces no larger than this, well under any frame limit.
const STDIN_CHUNK: usize = 64 * 1024;

/// How a session to the server is made: a byte stream, and the token for it.
#[async_trait::async_trait]
pub trait Connector: Send + Sync {
  async fn connect(&self) -> Result<Session, SessionError>;
}

/// `exec:`-style: each session is a new process whose stdio carries it.
pub struct CommandConnector {
  pub argv: Vec<String>,
  /// Spec §3.1. A server this daemon launches itself is paired with it by
  /// the launch, so the token may be empty.
  pub token: Vec<u8>,
}

impl CommandConnector {
  /// The connector of an `exec:COMMAND` address, as needy writes command
  /// endpoints elsewhere (`Client::connect`).
  pub fn from_address(address: &str) -> crate::Result<Self> {
    let invalid = || crate::Error::InvalidEndpoint(address.to_string());
    let command = address.strip_prefix("exec:").ok_or_else(invalid)?;
    let argv = shell_words::split(command).map_err(|_| invalid())?;
    if argv.is_empty() {
      return Err(invalid());
    }
    Ok(Self {
      argv,
      token: Vec::new(),
    })
  }
}

async fn connect_session<S>(io: S, token: &[u8]) -> Result<Session, SessionError>
where
  S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static,
{
  Session::connect(
    io,
    Hello::new().with_capabilities(WANTED.iter().map(|c| (*c).to_string()).collect()).with_token(token.to_vec()).with_implementation(
      rbep::Implementation {
        name: "needy".into(),
        version: env!("CARGO_PKG_VERSION").into(),
      },
    ),
  )
  .await
}

#[async_trait::async_trait]
impl Connector for CommandConnector {
  async fn connect(&self) -> Result<Session, SessionError> {
    let io = crate::command::spawn_stdio(&self.argv)?;
    connect_session(io, &self.token).await
  }
}

/// `unix:`-style: each session connects to a local Unix domain socket.
pub struct UnixConnector {
  pub path: PathBuf,
  /// Spec §3.1. A local socket paired with this daemon may use an empty token.
  pub token: Vec<u8>,
}

impl UnixConnector {
  /// The connector of a `unix:PATH` (or `unix:///abs/path`) address, matching
  /// `Client::connect`.
  pub fn from_address(address: &str) -> crate::Result<Self> {
    let invalid = || crate::Error::InvalidEndpoint(address.to_string());
    let rest = address.strip_prefix("unix:").ok_or_else(invalid)?;
    let path = rest.strip_prefix("//").unwrap_or(rest);
    if path.trim().is_empty() {
      return Err(invalid());
    }
    Ok(Self {
      path: PathBuf::from(path),
      token: Vec::new(),
    })
  }
}

#[async_trait::async_trait]
impl Connector for UnixConnector {
  async fn connect(&self) -> Result<Session, SessionError> {
    #[cfg(unix)]
    {
      let io = tokio::net::UnixStream::connect(&self.path).await?;
      connect_session(io, &self.token).await
    }
    #[cfg(not(unix))]
    {
      Err(SessionError::Io(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        format!("unix socket endpoint {} is not supported on this platform", self.path.display()),
      )))
    }
  }
}

/// Builds a [`Connector`] from an `exec:COMMAND` or `unix:PATH` address.
// TODO(endpoint-broker): addresses of endpoints reached through a broker
// are the next slice; until then only `exec:` and `unix:` are accepted.
pub fn connector_from_address(address: &str) -> crate::Result<Box<dyn Connector>> {
  if address.starts_with("exec:") {
    return Ok(Box::new(CommandConnector::from_address(address)?));
  }
  if address.starts_with("unix:") {
    return Ok(Box::new(UnixConnector::from_address(address)?));
  }
  Err(crate::Error::InvalidEndpoint(address.to_string()))
}

struct Process {
  info: ProcessInfo,
  signals: StreamSender,
}

struct CapacityBucket {
  max_procs: usize,
  semaphore: Arc<Semaphore>,
}

#[derive(Default)]
struct CapacityGate {
  buckets: Mutex<HashMap<String, CapacityBucket>>,
}

impl CapacityGate {
  async fn acquire(&self, executor_name: &str, policy: &needy_api_proto::v1::ExecutorCapacity) -> Result<OwnedSemaphorePermit, Status> {
    use needy_api_proto::v1::CapacityOnFull;

    if policy.max_procs == 0 {
      return Err(Status::invalid_argument("executor capacity max_procs must be greater than zero"));
    }
    let on_full = match CapacityOnFull::try_from(policy.on_full) {
      Ok(CapacityOnFull::Wait) => CapacityOnFull::Wait,
      Ok(CapacityOnFull::Reject) => CapacityOnFull::Reject,
      _ => return Err(Status::invalid_argument("executor capacity on_full is unspecified or unknown")),
    };
    let max_procs = usize::try_from(policy.max_procs).map_err(|_| Status::invalid_argument("executor capacity max_procs is out of range"))?;

    let semaphore = {
      let mut buckets = lock(&self.buckets);
      match buckets.get_mut(&policy.key) {
        Some(bucket) if bucket.max_procs == max_procs => bucket.semaphore.clone(),
        Some(bucket) if bucket.semaphore.available_permits() == bucket.max_procs => {
          bucket.max_procs = max_procs;
          bucket.semaphore = Arc::new(Semaphore::new(max_procs));
          bucket.semaphore.clone()
        }
        Some(_) => {
          return Err(Status::invalid_argument(format!(
            "capacity key {:?} is already active with a different max_procs limit",
            policy.key
          )));
        }
        None => {
          let semaphore = Arc::new(Semaphore::new(max_procs));
          buckets.insert(
            policy.key.clone(),
            CapacityBucket {
              max_procs,
              semaphore: semaphore.clone(),
            },
          );
          semaphore
        }
      }
    };

    match on_full {
      CapacityOnFull::Reject => semaphore
        .try_acquire_owned()
        .map_err(|_| Status::resource_exhausted(format!("executor {executor_name} is at its max_procs limit ({max_procs})"))),
      CapacityOnFull::Wait => semaphore
        .acquire_owned()
        .await
        .map_err(|_| Status::unavailable(format!("executor {executor_name} capacity gate closed"))),
      CapacityOnFull::Unspecified => unreachable!(),
    }
  }
}

pub struct EndpointExecutor {
  /// The executor's name, as `ExecStarted.executor` reports it.
  name: String,
  connector: Box<dyn Connector>,
  session: tokio::sync::Mutex<Option<Session>>,
  processes: Arc<Mutex<HashMap<String, Process>>>,
  capacity: CapacityGate,
  next: AtomicU64,
}

impl EndpointExecutor {
  pub fn new(name: impl Into<String>, connector: Box<dyn Connector>) -> Self {
    Self {
      name: name.into(),
      connector,
      session: tokio::sync::Mutex::new(None),
      processes: Arc::new(Mutex::new(HashMap::new())),
      capacity: CapacityGate::default(),
      next: AtomicU64::new(1),
    }
  }

  /// Builds an executor for an `exec:COMMAND` or `unix:PATH` address without
  /// dialing it yet.
  pub fn from_address(name: impl Into<String>, address: &str) -> crate::Result<Self> {
    Ok(Self::new(name, connector_from_address(address)?))
  }

  /// Connects to an `exec:COMMAND` or `unix:PATH` endpoint and completes the
  /// initial RBEP handshake.
  pub async fn connect(address: &str, name: impl Into<String>) -> crate::Result<Self> {
    let executor = Self::from_address(name, address)?;
    executor.session().await?;
    Ok(executor)
  }

  /// The session, made again when the last one ended.
  // TODO(endpoint-reconnect): processes of an ended session are lost; with
  // `exec.hold` they would be attached again. Re-open when the first server
  // offers it.
  pub async fn session(&self) -> Result<Session, Status> {
    let mut held = self.session.lock().await;
    if let Some(session) = held.as_ref()
      && !session.is_ended()
    {
      return Ok(session.clone());
    }
    let session = self.connector.connect().await.map_err(unavailable)?;
    *held = Some(session.clone());
    Ok(session)
  }

  /// Probes the remote endpoint's `$HOME` directory over RBEP `exec` when the
  /// endpoint grants the `exec` capability.
  ///
  /// RBEP `Welcome` does not report a home directory (RBEP spec §13 Q8), so
  /// without this probe `~` in executor paths, `path_map`, and `host_fs`
  /// `DEFAULT_EXCLUDES` (such as `~/.ssh` and `~/.claude`) would stay
  /// unexpanded. Returns `None` if `exec` is not granted, the probe fails or
  /// times out, or the returned value is not an absolute path.
  pub async fn probe_home(&self) -> Option<String> {
    let session = self.session().await.ok()?;
    if !session.welcome().capabilities.iter().any(|c| c == "exec") {
      return None;
    }
    let start = ExecStart {
      argv: vec!["/bin/sh".into(), "-c".into(), "printf %s \"$HOME\"".into()],
      no_stdin: true,
      ..Default::default()
    };
    let output = tokio::time::timeout(std::time::Duration::from_secs(5), async {
      let stream = crate::exec::ExecStream::start(self, start).await?;
      stream.run(None).await
    })
    .await
    .ok()?
    .ok()?;
    if output.exit.code != Some(0) {
      return None;
    }
    let home = String::from_utf8(output.stdout).ok()?.trim().to_string();
    if !home.starts_with('/') {
      return None;
    }
    let trimmed = home.trim_end_matches('/');
    Some(if trimmed.is_empty() {
      "/".to_string()
    } else {
      trimmed.to_string()
    })
  }

  /// Opens an exec stream and waits until the server started the command.
  async fn open(&self, session: &Session, start: &ExecStart, argv: Vec<String>) -> Result<(Stream, i64), Status> {
    let mut extensions = HashMap::new();
    if !start.run_id.is_empty() {
      extensions.insert("dev.needy.run".to_string(), start.run_id.clone().into_bytes());
    }
    let mut stream = session
      .open_exec(rbep::ExecStart {
        argv,
        cwd: start.cwd.clone(),
        env: start.env.clone(),
        clear_env: start.clear_env,
        tty: start.tty.map(|w| rbep::WindowSize {
          rows: w.rows,
          cols: w.cols,
        }),
        no_stdin: start.no_stdin,
        extensions,
      })
      .map_err(unavailable)?;
    let frame = match stream.receiver.recv().await {
      Ok(Some(frame)) => frame,
      Ok(None) => {
        return Err(Status::unavailable(format!(
          "the endpoint session ended before the command started: {}",
          stream.receiver.session_reason().unwrap_or_default()
        )));
      }
      Err(err) => {
        return Err(Status::unavailable(format!("the endpoint session ended before the command started: {err}")));
      }
    };
    match frame.body {
      Some(frame::Body::ExecOutput(rbep::ExecOutput {
        body: Some(rbep::exec_output::Body::Started(started)),
        ..
      })) => Ok((stream, started.pid)),
      Some(frame::Body::Close(close)) => Err(refused(close.code(), close.message)),
      // Nothing else comes before `started` (spec §5).
      other => Err(Status::internal(format!("the endpoint sent {other:?} before starting the command"))),
    }
  }
}

#[async_trait::async_trait]
impl Executor for EndpointExecutor {
  async fn exec(&self, mut requests: mpsc::Receiver<ExecRequest>) -> Result<Responses, Status> {
    let first = requests.recv().await.ok_or_else(|| Status::invalid_argument("an exec stream needs a start"))?;
    let (start, capacity) = match first.payload {
      Some(exec_request::Payload::Start(start)) => (start, None),
      Some(exec_request::Payload::LimitedStart(limited)) => {
        let start = limited.start.ok_or_else(|| Status::invalid_argument("a limited start needs a start"))?;
        let policy = limited.capacity.ok_or_else(|| Status::invalid_argument("a limited start needs a capacity policy"))?;
        (start, Some(policy))
      }
      Some(exec_request::Payload::Attach(_)) => {
        return Err(Status::unimplemented("an endpoint executor cannot attach to a process (no exec.hold)"));
      }
      _ => return Err(Status::invalid_argument("an exec stream starts with start or attach")),
    };
    if start.detach {
      return Err(Status::failed_precondition("an endpoint executor cannot keep a process after its client leaves (no exec.hold)"));
    }
    let permit = match capacity {
      Some(policy) => Some(self.capacity.acquire(&self.name, &policy).await?),
      None => None,
    };
    let session = self.session().await?;
    let opened = match self.open(&session, &start, start.argv.clone()).await {
      // Routing asks for the program of the same name on the executor's PATH
      // when the actor's absolute path does not exist there; an endpoint
      // resolves a bare name through its PATH.
      Err(status) if status.code() == tonic::Code::FailedPrecondition && start.search_path_if_missing && is_absolute(&start.argv) => {
        let mut argv = start.argv.clone();
        argv[0] = basename(&argv[0]);
        self.open(&session, &start, argv).await?
      }
      other => other?,
    };
    let (stream, pid) = opened;
    let process_id = format!("ep-{}", self.next.fetch_add(1, Ordering::SeqCst));
    let info = ProcessInfo {
      process_id: process_id.clone(),
      argv: start.argv.clone(),
      executor: self.name.clone(),
      pid,
      running: true,
      exited: None,
      tty: start.tty.is_some(),
      started_at_ms: needy_common::time::now_ms(),
      run_id: start.run_id.clone(),
      origin: start.origin,
      title: None,
      last_activity_ms: 0,
      // TODO(endpoint-exec-hold): discovery excludes these terminals until
      // owner-approved exec.hold support makes them attachable.
      attachable: Some(false),
      program_status: Vec::new(),
    };
    lock(&self.processes).insert(
      process_id.clone(),
      Process {
        info,
        signals: stream.sender.clone(),
      },
    );

    let (tx, rx) = mpsc::channel(64);
    let _ = tx
      .send(Ok(ExecResponse {
        diagnostic: None,
        payload: Some(exec_response::Payload::Started(ExecStarted {
          process_id: process_id.clone(),
          executor: self.name.clone(),
          pid,
          argv: start.argv.clone(),
          cwd: String::new(),
          term_fallback: None,
          supports_stage_file: false,
        })),
      }))
      .await;

    let sender = stream.sender.clone();
    tokio::spawn(async move {
      while let Some(request) = requests.recv().await {
        let body = match request.payload {
          Some(exec_request::Payload::Stdin(bytes)) => {
            for chunk in bytes.chunks(STDIN_CHUNK) {
              if sender.send(input(rbep::exec_input::Body::Stdin(chunk.to_vec()))).await.is_err() {
                return;
              }
            }
            continue;
          }
          Some(exec_request::Payload::StdinEof(_)) => rbep::exec_input::Body::StdinEof(true),
          Some(exec_request::Payload::Signal(name)) => rbep::exec_input::Body::Signal(name.trim_start_matches("SIG").to_string()),
          Some(exec_request::Payload::Resize(w)) => rbep::exec_input::Body::Resize(rbep::WindowSize {
            rows: w.rows,
            cols: w.cols,
          }),
          Some(exec_request::Payload::Detach(_)) => {
            tracing::warn!("an endpoint executor cannot detach a process (no exec.hold); the request is ignored");
            continue;
          }
          _ => continue,
        };
        if sender.send(input(body)).await.is_err() {
          return;
        }
      }
      // The client left without detaching: the server ends the command.
      sender.close(rbep::StatusCode::Cancelled, "the client left");
    });

    let processes = self.processes.clone();
    let mut receiver = stream.receiver;
    tokio::spawn(async move {
      let _permit = permit;
      let mut exited = None;
      loop {
        let frame = match receiver.recv().await {
          Ok(Some(frame)) => frame,
          Ok(None) => {
            let reason = receiver.session_reason().unwrap_or_else(|| "the endpoint stream ended".into());
            let _ = tx.send(Ok(payload(exec_response::Payload::Ended(needy_api_proto::v1::ExecEnded { reason })))).await;
            break;
          }
          Err(err) => {
            let reason = receiver.session_reason().unwrap_or_else(|| err.to_string());
            let _ = tx.send(Ok(payload(exec_response::Payload::Ended(needy_api_proto::v1::ExecEnded { reason })))).await;
            break;
          }
        };
        let out = match frame.body {
          Some(frame::Body::ExecOutput(output)) => match output.body {
            Some(rbep::exec_output::Body::Stdout(bytes)) => exec_response::Payload::Stdout(bytes),
            Some(rbep::exec_output::Body::Stderr(bytes)) => exec_response::Payload::Stderr(bytes),
            Some(rbep::exec_output::Body::Exited(status)) => {
              let status = match status.status {
                Some(rbep::exec_exited::Status::Code(code)) => ExecExited {
                  code: Some(code),
                  signal: String::new(),
                },
                Some(rbep::exec_exited::Status::Signal(name)) => ExecExited {
                  code: None,
                  signal: format!("SIG{name}"),
                },
                None => ExecExited {
                  code: None,
                  signal: String::new(),
                },
              };
              exited = Some(status.clone());
              exec_response::Payload::Exited(status)
            }
            // REVIEW: needy's exec stream has no message for a signal the
            // executor could not deliver (RBEP `signal_unsupported`); the
            // process keeps running and the client is not told.
            Some(rbep::exec_output::Body::SignalUnsupported(name)) => {
              tracing::warn!(signal = %name, "the endpoint cannot deliver this signal");
              continue;
            }
            _ => continue,
          },
          Some(frame::Body::Close(close)) => {
            if close.code() != rbep::StatusCode::Ok {
              let _ = tx.send(Ok(payload(exec_response::Payload::Error(close.message)))).await;
            }
            break;
          }
          _ => continue,
        };
        if tx.send(Ok(payload(out))).await.is_err() {
          break;
        }
      }
      if let Some(process) = lock(&processes).get_mut(&process_id) {
        process.info.running = false;
        process.info.exited = exited;
      }
    });

    Ok(Box::pin(ReceiverStream::new(rx)))
  }

  async fn list_processes(&self, request: ListProcessesRequest) -> Result<ListProcessesResponse, Status> {
    let processes = lock(&self.processes)
      .values()
      .filter(|p| request.run_id.is_empty() || p.info.run_id == request.run_id)
      .map(|p| p.info.clone())
      .collect();
    Ok(ListProcessesResponse { processes })
  }

  async fn kill_process(&self, request: KillProcessRequest) -> Result<(), Status> {
    let sender = lock(&self.processes)
      .get(&request.process_id)
      .filter(|p| p.info.running)
      .map(|p| p.signals.clone())
      .ok_or_else(|| Status::not_found(format!("no running process {}", request.process_id)))?;
    let signal = if request.signal.is_empty() {
      "TERM".to_string()
    } else {
      request.signal.trim_start_matches("SIG").to_string()
    };
    sender.send(input(rbep::exec_input::Body::Signal(signal))).await.map_err(unavailable)
  }

  async fn fs_session(&self) -> Result<FsSession, Status> {
    let session = self.session().await?;
    Ok(super::fs::session(session))
  }
}

fn input(body: rbep::exec_input::Body) -> frame::Body {
  frame::Body::ExecInput(rbep::ExecInput { body: Some(body) })
}

fn payload(payload: exec_response::Payload) -> ExecResponse {
  ExecResponse {
    diagnostic: None,
    payload: Some(payload),
  }
}

/// A refused stream's status, as `ProcessService` would report it.
fn refused(code: rbep::StatusCode, message: String) -> Status {
  match code {
    // A command that cannot start (spec §5) is needy's FAILED_PRECONDITION.
    rbep::StatusCode::NotFound | rbep::StatusCode::Invalid => Status::failed_precondition(message),
    rbep::StatusCode::Permission => Status::permission_denied(message),
    rbep::StatusCode::Unsupported => Status::unimplemented(message),
    rbep::StatusCode::Unavailable => Status::unavailable(message),
    rbep::StatusCode::Cancelled => Status::cancelled(message),
    _ => Status::internal(message),
  }
}

fn unavailable(error: SessionError) -> Status {
  Status::unavailable(error.to_string())
}

fn is_absolute(argv: &[String]) -> bool {
  argv.first().is_some_and(|a| a.starts_with('/'))
}

fn basename(path: &str) -> String {
  path.rsplit('/').next().unwrap_or(path).to_string()
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
  mutex.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
#[path = "executor_test.rs"]
mod tests;
