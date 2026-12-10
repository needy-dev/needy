//! Local HTTP/2 multiplexing proxy for `proxy_command` transports (such as
//! `cloudflared access tcp ...` or `ssh -W ...`).
//!
//! Each `needy` CLI invocation and `execution-holder` that targets the same
//! `proxy_command` argv shares a single local Unix domain socket backed by one
//! long-lived HTTP/2 connection through the proxy command's stdio. When all
//! streams finish and the socket stays idle for [`DEFAULT_IDLE_SECS`], the
//! background proxy removes its socket, terminates the proxy command, and exits.

#[cfg(any(unix, test))]
use std::path::Path;
use std::path::PathBuf;

use anyhow::Result;
use needy_api_client::Client;

/// Default idle shutdown timeout (10 minutes) once no streams are active.
pub const DEFAULT_IDLE_SECS: u64 = 600;

/// Environment variable to opt out of the local `proxy_command` multiplexer and
/// dial each invocation directly through `Client::connect_command`.
pub const DISABLE_ENV: &str = "NEEDY_NO_PROXY_COMMAND_MUX";

#[derive(clap::Args)]
pub struct Args {
  /// Local Unix domain socket path to bind.
  #[arg(long)]
  pub socket: PathBuf,
  /// Idle shutdown timeout in seconds once no streams are active.
  #[arg(long, default_value_t = DEFAULT_IDLE_SECS)]
  pub idle_secs: u64,
}

/// Connects to a `proxy_command` endpoint, transparently multiplexing through
/// the local HTTP/2 proxy when available and falling back to a direct
/// `Client::connect_command` connection otherwise.
pub async fn connect(argv: Vec<String>) -> needy_api_client::Result<Client> {
  connect_with(argv, false).await
}

/// [`connect`] with HTTP/2 keepalive enabled for long-lived interactive streams.
pub async fn connect_kept_alive(argv: Vec<String>) -> needy_api_client::Result<Client> {
  connect_with(argv, true).await
}

/// Background inventory never falls back to an interactive connector. A
/// shared mux has private stdio and keeps its existing idle lifetime.
pub(crate) async fn connect_discovery(argv: Vec<String>) -> needy_api_client::Result<Client> {
  match ensure_address(&argv).await {
    Some(address) => Client::connect(&address).await,
    None => Err(needy_api_client::Error::Connector {
      reason: "connector.background_unavailable",
      program: argv.first().cloned().unwrap_or_default(),
      message: "background connection unavailable; prepare it with needy config context check".into(),
      exit_code: None,
    }),
  }
}

async fn connect_with(argv: Vec<String>, keep_alive: bool) -> needy_api_client::Result<Client> {
  if let Some(addr) = ensure_address(&argv).await {
    let connected = if keep_alive {
      Client::connect_kept_alive(&addr).await
    } else {
      Client::connect(&addr).await
    };
    match connected {
      Ok(client) => return Ok(client),
      Err(error) => {
        tracing::debug!("proxy-command mux at {addr} failed, falling back to direct connect: {error}");
      }
    }
  }
  if keep_alive {
    Client::connect_command_kept_alive(argv).await
  } else {
    Client::connect_command(argv).await
  }
}

/// Ensures a local HTTP/2 multiplexing proxy is running for `argv` and returns
/// its `unix://...` address, or `None` when disabled, unsupported, or startup
/// failed (callers should fall back to `Client::connect_command`).
pub async fn ensure_address(argv: &[String]) -> Option<String> {
  if argv.is_empty() || std::env::var_os(DISABLE_ENV).is_some_and(|v| !v.is_empty()) {
    return None;
  }
  #[cfg(unix)]
  {
    unix::ensure_address(argv).await
  }
  #[cfg(not(unix))]
  {
    // TODO(proxy-command-mux-windows): named-pipe multiplexing on Windows is
    // deferred until Windows client transport support is prioritized; fall back
    // to direct `Client::connect_command`.
    let _ = argv;
    None
  }
}

/// Runs the background `proxy-command` HTTP/2 multiplexer server.
pub async fn run(args: Args) -> Result<i32> {
  #[cfg(unix)]
  {
    unix::run(args).await
  }
  #[cfg(not(unix))]
  {
    let _ = args;
    anyhow::bail!("proxy-command multiplexing is only supported on Unix platforms")
  }
}

/// Deterministic Unix socket path for a `proxy_command` argv under `dir`.
#[cfg(any(unix, test))]
pub(crate) fn socket_path(dir: &Path, argv: &[String]) -> PathBuf {
  use sha2::{Digest as _, Sha256};
  let encoded = serde_json::to_vec(argv).unwrap_or_default();
  let digest = Sha256::digest(&encoded);
  let mut hex = String::with_capacity(16);
  for byte in &digest[..8] {
    use std::fmt::Write as _;
    let _ = write!(&mut hex, "{byte:02x}");
  }
  dir.join(format!("proxy-command-{hex}.sock"))
}

#[cfg(unix)]
mod unix {
  use std::io::Read as _;
  use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
  #[cfg(any(unix, test))]
  use std::path::Path;
  use std::path::PathBuf;
  use std::pin::Pin;
  use std::process::Stdio;
  use std::sync::atomic::{AtomicUsize, Ordering};
  use std::sync::{Arc, Mutex as StdMutex};
  use std::task::{Context, Poll};
  use std::time::{Duration, Instant};

  use anyhow::{Context as _, Result};
  use http::{Request, Response, StatusCode};
  use hyper::body::{Body, Frame, Incoming, SizeHint};
  use hyper::service::service_fn;
  use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
  use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt as _, ReadBuf};
  use tokio::net::{UnixListener, UnixStream};
  use tokio::process::{Child, ChildStdin, ChildStdout};
  use tokio::sync::{Mutex, Notify};

  use super::{Args, socket_path};

  /// Maximum Unix `sun_path` length on macOS is 104 bytes (including NUL).
  /// Leave margin so `.sock` and `.lock` siblings always fit safely.
  const MAX_UNIX_PATH_BYTES: usize = 96;

  fn mux_dir(argv: &[String]) -> Result<PathBuf> {
    let preferred = crate::paths::Paths::resolve().map(|p| p.runtime).unwrap_or_else(|_| std::env::temp_dir());
    let candidate = socket_path(&preferred, argv);
    if candidate.as_os_str().len() <= MAX_UNIX_PATH_BYTES {
      return Ok(preferred);
    }
    // SAFETY: geteuid has no preconditions and changes no process state.
    let uid = unsafe { libc::geteuid() };
    Ok(std::env::temp_dir().join(format!("needy-mux-{uid}")))
  }

  pub(super) async fn ensure_address(argv: &[String]) -> Option<String> {
    let dir = mux_dir(argv).ok()?;
    let sock = socket_path(&dir, argv);
    let addr = format!("unix://{}", sock.display());

    // Fast path: socket is already live (no lock, no spawn).
    if UnixStream::connect(&sock).await.is_ok() {
      return Some(addr);
    }

    if let Err(error) = needy_api_server::create_private_dir(&dir) {
      tracing::debug!("proxy-command mux: cannot create runtime dir {}: {error}", dir.display());
      return None;
    }

    let lock_path = sock.with_extension("lock");
    let lock_file = tokio::task::spawn_blocking(move || -> std::io::Result<std::fs::File> {
      let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&lock_path)?;
      file.lock()?;
      Ok(file)
    })
    .await
    .ok()?
    .ok()?;

    // Re-check under lock: a concurrent `needy` invocation may have started it.
    if UnixStream::connect(&sock).await.is_ok() {
      drop(lock_file);
      return Some(addr);
    }

    // Stale socket left by a crashed mux process.
    let _ = std::fs::remove_file(&sock);

    let exe = std::env::current_exe().ok()?;
    let payload = serde_json::to_vec(argv).ok()?;
    let mut child = match spawn_mux(&exe, &sock, &payload).await {
      Ok(child) => child,
      Err(error) => {
        tracing::debug!("proxy-command mux: spawn failed: {error:#}");
        drop(lock_file);
        return None;
      }
    };

    // Wait for the mux server to establish the upstream HTTP/2 tunnel and bind
    // its Unix socket. If the mux exits early (e.g. broken proxy_command or
    // interactive auth prompt), return `None` right away so the caller falls
    // back to `Client::connect_command` with inherited stderr.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut backoff = Duration::from_millis(15);
    while Instant::now() < deadline {
      if UnixStream::connect(&sock).await.is_ok() {
        drop(lock_file);
        return Some(addr);
      }
      if let Ok(Some(status)) = child.try_wait() {
        tracing::debug!("proxy-command mux exited before binding ({status}); falling back to direct connect");
        drop(lock_file);
        return None;
      }
      tokio::time::sleep(backoff).await;
      backoff = (backoff * 2).min(Duration::from_millis(50));
    }

    tracing::debug!("proxy-command mux: timed out waiting for {}", sock.display());
    drop(lock_file);
    None
  }

  async fn spawn_mux(exe: &Path, sock: &Path, payload: &[u8]) -> Result<Child> {
    let mut cmd = tokio::process::Command::new(exe);
    cmd.args(["proxy-command", "--socket"]).arg(sock).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
    // Detach into its own session so Ctrl+C in the calling CLI does not kill
    // the shared background proxy.
    // SAFETY: setsid is async-signal-safe and touches no Rust state after fork.
    unsafe {
      cmd.pre_exec(|| {
        if libc::setsid() == -1 {
          return Err(std::io::Error::last_os_error());
        }
        Ok(())
      });
    }
    let mut child = cmd.spawn().context("cannot spawn proxy-command multiplexer")?;
    let mut stdin = child.stdin.take().context("proxy-command mux stdin pipe missing")?;
    // Deliver the proxy_command argv (which may contain tokens) over the
    // anonymous stdin pipe so it never appears in `ps` or on disk.
    let write_res = stdin.write_all(payload).await;
    drop(stdin);
    if let Err(error) = write_res {
      if let Err(cleanup) = child.kill().await {
        tracing::debug!("proxy-command mux startup cleanup: {cleanup}");
      }
      return Err(error).context("cannot write proxy_command argv to mux");
    }
    Ok(child)
  }

  pub(super) async fn run(args: Args) -> Result<i32> {
    let mut raw = Vec::new();
    std::io::stdin().read_to_end(&mut raw).context("cannot read proxy_command argv from stdin")?;
    let argv: Vec<String> = serde_json::from_slice(&raw).context("invalid proxy_command argv JSON")?;
    anyhow::ensure!(!argv.is_empty() && !argv[0].is_empty(), "proxy_command argv cannot be empty");

    // Verify the upstream HTTP/2 tunnel is actually speaking gRPC before
    // binding the Unix socket: `hyper`'s h2 handshake returns as soon as the
    // client preface is buffered, before the peer's SETTINGS arrive. Sending a
    // role-neutral `Health.Check` ensures a failing or interactive
    // `proxy_command` exits early so the calling CLI falls back to
    // `Client::connect_command` with inherited stderr.
    let upstream = Arc::new(Upstream::new(argv));
    upstream.probe_health().await?;

    if let Some(parent) = args.socket.parent().filter(|p| !p.as_os_str().is_empty()) {
      needy_api_server::create_private_dir(parent)?;
    }
    let _ = std::fs::remove_file(&args.socket);
    let listener = UnixListener::bind(&args.socket).with_context(|| format!("cannot bind mux socket {}", args.socket.display()))?;
    let _ = std::fs::set_permissions(&args.socket, std::fs::Permissions::from_mode(0o600));

    let idle = Duration::from_secs(args.idle_secs.max(1));
    let code = serve_listener_with_upstream(listener, upstream, idle).await;
    let _ = std::fs::remove_file(&args.socket);
    code
  }

  #[cfg(test)]
  pub(super) async fn serve_listener(listener: UnixListener, argv: Vec<String>, idle: Duration) -> Result<i32> {
    serve_listener_with_upstream(listener, Arc::new(Upstream::new(argv)), idle).await
  }

  async fn serve_listener_with_upstream(listener: UnixListener, upstream: Arc<Upstream>, idle: Duration) -> Result<i32> {
    let activity = Arc::new(Activity::new());
    let shutdown = Arc::new(Notify::new());

    // Idle watchdog: shuts down cleanly once no streams are active for `idle`.
    let watchdog_activity = activity.clone();
    let watchdog_shutdown = shutdown.clone();
    let poll_every = (idle / 4).clamp(Duration::from_millis(50), Duration::from_secs(30));
    tokio::spawn(async move {
      loop {
        tokio::time::sleep(poll_every).await;
        if watchdog_activity.is_idle_for(idle) {
          watchdog_shutdown.notify_waiters();
          return;
        }
      }
    });

    // Signal handler so `SIGTERM`/`SIGINT` removes the socket and reaps child.
    let sig_shutdown = shutdown.clone();
    tokio::spawn(async move {
      let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
      let ctrl_c = tokio::signal::ctrl_c();
      tokio::select! {
        _ = ctrl_c => {}
        _ = async {
          if let Some(ref mut s) = term {
            let _ = s.recv().await;
          } else {
            std::future::pending::<()>().await;
          }
        } => {}
      }
      sig_shutdown.notify_waiters();
    });

    loop {
      tokio::select! {
        accepted = listener.accept() => {
          let (stream, _) = match accepted {
            Ok(pair) => pair,
            Err(error) => {
              tracing::debug!("proxy-command mux accept error: {error}");
              continue;
            }
          };
          let upstream = upstream.clone();
          let activity = activity.clone();
          tokio::spawn(async move {
            let io = TokioIo::new(stream);
            let svc = service_fn(move |req: Request<Incoming>| {
              let upstream = upstream.clone();
              let activity = activity.clone();
              async move { handle_request(upstream, activity, req).await }
            });
            let mut builder = hyper::server::conn::http2::Builder::new(TokioExecutor::new());
            builder.timer(TokioTimer::new()).keep_alive_interval(Duration::from_secs(20)).keep_alive_timeout(Duration::from_secs(30));
            if let Err(error) = builder.serve_connection(io, svc).await {
              tracing::debug!("proxy-command mux downstream closed: {error}");
            }
          });
        }
        () = shutdown.notified() => {
          break;
        }
      }
    }

    upstream.close().await;
    Ok(0)
  }

  async fn handle_request(
    upstream: Arc<Upstream>,
    activity: Arc<Activity>,
    req: Request<Incoming>,
  ) -> Result<Response<TrackedBody>, hyper::Error> {
    let guard = activity.enter();
    match upstream.forward(req).await {
      Ok(resp) => Ok(resp.map(|body| TrackedBody {
        inner: Some(body),
        _guard: Some(guard),
      })),
      Err(error) => {
        tracing::debug!("proxy-command mux upstream error: {error:#}");
        drop(guard);
        let mut resp = Response::new(TrackedBody {
          inner: None,
          _guard: None,
        });
        *resp.status_mut() = StatusCode::BAD_GATEWAY;
        Ok(resp)
      }
    }
  }

  /// Wraps a streaming HTTP/2 response body so [`Activity`] counts the stream
  /// as active until the entire response (including streaming RPCs and
  /// trailers) has been consumed or dropped.
  struct TrackedBody {
    inner: Option<Incoming>,
    _guard: Option<ActivityGuard>,
  }

  impl Body for TrackedBody {
    type Data = hyper::body::Bytes;
    type Error = hyper::Error;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
      match self.inner.as_mut() {
        Some(inner) => Pin::new(inner).poll_frame(cx),
        None => Poll::Ready(None),
      }
    }

    fn is_end_stream(&self) -> bool {
      self.inner.as_ref().is_none_or(Body::is_end_stream)
    }

    fn size_hint(&self) -> SizeHint {
      self.inner.as_ref().map(Body::size_hint).unwrap_or_else(|| SizeHint::with_exact(0))
    }
  }

  struct Activity {
    active: AtomicUsize,
    last: StdMutex<Instant>,
  }

  impl Activity {
    fn new() -> Self {
      Self {
        active: AtomicUsize::new(0),
        last: StdMutex::new(Instant::now()),
      }
    }

    fn enter(self: &Arc<Self>) -> ActivityGuard {
      self.active.fetch_add(1, Ordering::SeqCst);
      *self.last.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
      ActivityGuard {
        activity: self.clone(),
      }
    }

    fn is_idle_for(&self, idle: Duration) -> bool {
      if self.active.load(Ordering::SeqCst) > 0 {
        return false;
      }
      self.last.lock().unwrap_or_else(|e| e.into_inner()).elapsed() >= idle
    }
  }

  struct ActivityGuard {
    activity: Arc<Activity>,
  }

  impl Drop for ActivityGuard {
    fn drop(&mut self) {
      *self.activity.last.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
      self.activity.active.fetch_sub(1, Ordering::SeqCst);
    }
  }

  enum ProxyBody {
    Incoming(Incoming),
    Static(Option<hyper::body::Bytes>),
  }

  impl Body for ProxyBody {
    type Data = hyper::body::Bytes;
    type Error = hyper::Error;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
      match &mut *self {
        Self::Incoming(inner) => Pin::new(inner).poll_frame(cx),
        Self::Static(bytes) => Poll::Ready(bytes.take().map(|b| Ok(Frame::data(b)))),
      }
    }

    fn is_end_stream(&self) -> bool {
      match self {
        Self::Incoming(inner) => inner.is_end_stream(),
        Self::Static(bytes) => bytes.is_none(),
      }
    }

    fn size_hint(&self) -> SizeHint {
      match self {
        Self::Incoming(inner) => inner.size_hint(),
        Self::Static(Some(b)) => SizeHint::with_exact(b.len() as u64),
        Self::Static(None) => SizeHint::with_exact(0),
      }
    }
  }

  struct UpstreamConn {
    sender: hyper::client::conn::http2::SendRequest<ProxyBody>,
    driver: tokio::task::JoinHandle<()>,
  }

  struct Upstream {
    argv: Vec<String>,
    conn: Mutex<Option<UpstreamConn>>,
  }

  impl Upstream {
    fn new(argv: Vec<String>) -> Self {
      Self {
        argv,
        conn: Mutex::new(None),
      }
    }

    async fn get_sender(&self) -> Result<hyper::client::conn::http2::SendRequest<ProxyBody>> {
      let mut slot = self.conn.lock().await;
      if let Some(existing) = slot.as_ref()
        && !existing.sender.is_closed()
      {
        return Ok(existing.sender.clone());
      }
      if let Some(old) = slot.take() {
        old.driver.abort();
      }
      let fresh = Self::dial(&self.argv).await?;
      let sender = fresh.sender.clone();
      *slot = Some(fresh);
      Ok(sender)
    }

    async fn invalidate(&self) {
      let old = self.conn.lock().await.take();
      if let Some(old) = old {
        old.driver.abort();
        // Await the abort so the connector's kill-on-drop runs before a
        // failed startup lets the mux process exit.
        if let Err(error) = old.driver.await
          && !error.is_cancelled()
        {
          tracing::debug!("proxy-command driver shutdown: {error}");
        }
      }
    }

    async fn close(&self) {
      self.invalidate().await;
    }

    /// Sends a role-neutral gRPC `Health.Check` on the warmed HTTP/2 tunnel to
    /// verify the `proxy_command` actually reached a speaking gRPC server.
    async fn probe_health(&self) -> Result<()> {
      // This deadline belongs to the mux itself: a discovery client may
      // leave before startup publishes a socket or starts its idle watchdog.
      let result = tokio::time::timeout(Duration::from_secs(4), self.check_health()).await;
      match result {
        Ok(Ok(())) => Ok(()),
        failed => {
          self.close().await;
          match failed {
            Ok(Err(error)) => Err(error),
            Err(_) => anyhow::bail!("proxy-command startup timed out"),
            Ok(Ok(())) => unreachable!(),
          }
        }
      }
    }

    async fn check_health(&self) -> Result<()> {
      let mut sender = self.get_sender().await?;
      sender.ready().await.context("upstream HTTP/2 tunnel not ready")?;
      let req = Request::builder()
        .method(http::Method::POST)
        .uri("http://proxy-command.invalid/needy.v1.HealthService/Check")
        .header(http::header::CONTENT_TYPE, "application/grpc")
        .header(http::header::TE, "trailers")
        .body(ProxyBody::Static(Some(hyper::body::Bytes::from_static(&[0, 0, 0, 0, 0]))))?;
      let resp = sender.send_request(req).await.context("upstream Health.Check failed")?;
      anyhow::ensure!(resp.status().is_success(), "upstream Health.Check returned HTTP {}", resp.status());
      Ok(())
    }

    async fn forward(&self, mut req: Request<Incoming>) -> Result<Response<Incoming>> {
      // Rewrite URI to a canonical origin-form HTTP/2 request targeting the
      // tunnelled authority so hyper's h2 client accepts it cleanly.
      let path = req.uri().path_and_query().map(|pq| pq.as_str()).unwrap_or("/");
      *req.uri_mut() = http::Uri::builder().scheme("http").authority("proxy-command.invalid").path_and_query(path).build()?;
      let req = req.map(ProxyBody::Incoming);

      let mut sender = self.get_sender().await?;
      if sender.ready().await.is_err() {
        self.invalidate().await;
        sender = self.get_sender().await?;
        sender.ready().await?;
      }
      match sender.send_request(req).await {
        Ok(resp) => Ok(resp),
        Err(error) => {
          self.invalidate().await;
          Err(error.into())
        }
      }
    }

    async fn dial(argv: &[String]) -> Result<UpstreamConn> {
      let (program, args) = argv.split_first().context("empty proxy_command argv")?;
      let mut child = tokio::process::Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("cannot start proxy_command {program}"))?;
      let input = child.stdin.take().context("proxy_command stdin missing")?;
      let output = child.stdout.take().context("proxy_command stdout missing")?;
      let io = TokioIo::new(PipedIo { input, output });
      let mut builder = hyper::client::conn::http2::Builder::new(TokioExecutor::new());
      builder
        .timer(TokioTimer::new())
        .keep_alive_interval(Duration::from_secs(20))
        .keep_alive_timeout(Duration::from_secs(30))
        .keep_alive_while_idle(true);
      let (sender, connection) = builder.handshake(io).await.context("HTTP/2 handshake through proxy_command failed")?;
      // Hold `child` inside the driver task so aborting or finishing the
      // connection terminates and reaps the subprocess (`kill_on_drop(true)`).
      let driver = tokio::spawn(async move {
        let mut child: Child = child;
        if let Err(error) = connection.await {
          tracing::debug!("proxy-command upstream HTTP/2 ended: {error}");
        }
        let _ = child.start_kill();
        let _ = child.wait().await;
      });
      Ok(UpstreamConn { sender, driver })
    }
  }

  struct PipedIo {
    input: ChildStdin,
    output: ChildStdout,
  }

  impl AsyncRead for PipedIo {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
      Pin::new(&mut self.output).poll_read(cx, buf)
    }
  }

  impl AsyncWrite for PipedIo {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
      Pin::new(&mut self.input).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
      Pin::new(&mut self.input).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
      Pin::new(&mut self.input).poll_shutdown(cx)
    }
  }
}

#[cfg(test)]
#[path = "proxy_command_test.rs"]
mod tests;
